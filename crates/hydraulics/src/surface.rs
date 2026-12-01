//! Surface-flow engine wrapper over `hydr::solver::Solver<CpuRuntime>`.

use arus_geo::TerrainGrid;
use arus_jobs::{CancellationToken, StepBudget};
use arus_model_api::{
    AdvanceOutcome, AdvanceSummary, CellSample, CheckpointPackage, ModelError, Result, StepSummary,
    WaterBudget,
};
use hydr::grid::CartesianGrid;
use hydr::model::{CellState, Domain, SpatialReference as HydrSpatialReference};
use hydr::solver::{
    AdvanceReport, AdvanceStatus, BaseflowConfig, CellResult, CoastalForcing, ForcingSchedule,
    GroundwaterConfig, InitialState, Solver, SolverConfig, SolverSetup, SubgridTerrain,
    WaterLedger,
};

use crate::codec::{decode_snapshot, encode_snapshot};
use crate::runtime::{ReferenceRuntime, reference_cpu_client};

/// Converts an `arus_geo::TerrainGrid` and row-major Manning roughness array into a checked
/// `hydr::model::Domain`. Nodata (`None`) terrain cells map to inactive hydraulic cells.
pub fn domain_from_terrain(terrain: &TerrainGrid, manning: Vec<f64>) -> Result<Domain> {
    let spec = terrain.grid();
    let grid = CartesianGrid::new(spec.columns, spec.rows, spec.dx_m, spec.dy_m)
        .map_err(|error| ModelError::InvalidInput(error.to_string()))?;
    let reference = HydrSpatialReference::new(
        terrain.reference().projected_crs.clone(),
        terrain.reference().vertical_datum.clone(),
        terrain.reference().origin_m,
    )
    .map_err(|error| ModelError::InvalidInput(error.to_string()))?;
    let active = terrain.active_mask();
    let bed: Vec<f64> = terrain
        .cells()
        .iter()
        .map(|cell| cell.unwrap_or(0.0))
        .collect();
    Domain::new(grid, bed, manning, active, reference)
        .map_err(|error| ModelError::InvalidInput(error.to_string()))
}

/// Named projected coordinate probe evaluated at accepted solver steps.
#[derive(Debug, Clone, PartialEq)]
pub struct LocationProbe {
    pub id: String,
    pub x_m: f64,
    pub y_m: f64,
}

/// Sample emitted for one `LocationProbe` at one accepted solver time.
#[derive(Debug, Clone, PartialEq)]
pub struct ProbeSample {
    pub id: String,
    pub time_s: f64,
    pub sample: CellSample,
}

/// Conservation, momentum, and energy diagnostics recorded across an in-place bed update.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BedUpdateDiagnostics {
    pub max_abs_bed_delta_m: f64,
    pub volume_before_m3: f64,
    pub volume_after_m3: f64,
    pub volume_delta_m3: f64,
    pub momentum_l2_before: f64,
    pub momentum_l2_after: f64,
    pub potential_energy_delta_j: f64,
    pub wet_cells_modified: usize,
}

/// Classification of terrain-elevation updates.
///
/// Neither variant represents process-based sediment transport or geotechnical erosion.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum BreachMode {
    /// Permanent terrain modification applied outside dynamic breach progression.
    StaticIntervention,
    /// Time-scheduled prescribed bed lowering (not process-based erosion).
    PrescribedBreach,
}

/// User-prescribed bed-lowering schedule applied in discrete substeps (not process-based erosion).
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct PrescribedBreachSchedule {
    pub breach_kind: BreachMode,
    pub start_time_s: f64,
    pub duration_s: f64,
    pub substeps: usize,
    /// `(cell_index, delta_z_m)` target total bed elevation shifts (`delta_z_m <= 0.0` for breaches).
    pub target_cells: Vec<(usize, f64)>,
}

const WATER_DENSITY_KG_M3: f64 = 1000.0;
const STANDING_WATER_RAISE_GUARD_M: f64 = 0.05;

/// Deterministic CPU `F64` shallow-water engine wrapping `hydr::solver::Solver`.
pub struct SurfaceEngine {
    solver: Solver<ReferenceRuntime>,
    observed_steps: usize,
}

impl SurfaceEngine {
    /// Constructs a checked CPU `F64` surface solver.
    pub fn new(setup: SolverSetup, initial: InitialState) -> Result<Self> {
        let solver = Solver::new(reference_cpu_client(), setup, initial)
            .map_err(|error| ModelError::Engine(error.to_string()))?;
        Ok(Self {
            solver,
            observed_steps: 0,
        })
    }

    /// Attaches opt-in coastal wind, Coriolis, and atmospheric pressure forcing (`hydr 0.2.0`).
    pub fn with_coastal_forcing(mut self, coastal: CoastalForcing) -> Result<Self> {
        self.solver = self
            .solver
            .with_coastal_forcing(coastal)
            .map_err(|error| ModelError::InvalidInput(error.to_string()))?;
        Ok(self)
    }

    /// Updates opt-in coastal wind, Coriolis, and atmospheric pressure forcing between intervals.
    pub fn set_coastal_forcing(&mut self, coastal: CoastalForcing) -> Result<()> {
        self.solver
            .set_coastal_forcing(coastal)
            .map_err(|error| ModelError::InvalidInput(error.to_string()))
    }

    /// Returns the active coastal momentum forcing configuration.
    pub fn coastal_forcing(&self) -> CoastalForcing {
        self.solver.coastal_forcing()
    }

    /// Attaches opt-in subgrid terrain storage-elevation and face-conveyance tables.
    pub fn with_subgrid_terrain(mut self, subgrid: SubgridTerrain) -> Result<Self> {
        self.solver = self
            .solver
            .with_subgrid_terrain(subgrid)
            .map_err(|error| ModelError::InvalidInput(error.to_string()))?;
        Ok(self)
    }

    /// Attaches opt-in 2D subsurface baseflow routing and valley exfiltration.
    pub fn with_baseflow(mut self, baseflow: BaseflowConfig) -> Result<Self> {
        self.solver = self
            .solver
            .with_baseflow(baseflow)
            .map_err(|error| ModelError::InvalidInput(error.to_string()))?;
        Ok(self)
    }

    /// Returns accepted per-cell subsurface baseflow storage (`m`) when baseflow is attached.
    pub fn baseflow_storage(&self) -> Option<&[f64]> {
        self.solver.baseflow_storage()
    }

    /// Attaches an opt-in 2D unconfined Darcy groundwater aquifer with optional root-zone water balance.
    pub fn with_groundwater(mut self, groundwater: GroundwaterConfig) -> Result<Self> {
        self.solver = self
            .solver
            .with_groundwater(groundwater)
            .map_err(|error| ModelError::InvalidInput(error.to_string()))?;
        Ok(self)
    }

    /// Returns accepted per-cell equivalent groundwater storage (`m`), if attached.
    pub fn groundwater_storage(&self) -> Option<&[f64]> {
        self.solver.groundwater_storage()
    }

    /// Computes accepted per-cell groundwater hydraulic head (`m`), if attached.
    pub fn groundwater_head(&self) -> Option<Vec<f64>> {
        self.solver.groundwater_head()
    }

    /// Returns accepted per-cell root-zone moisture storage (`m`), if configured.
    pub fn root_zone_storage(&self) -> Option<&[f64]> {
        self.solver.root_zone_storage()
    }

    /// Computes per-cell water-surface elevation (`m`) using subgrid stage inversion when attached.
    pub fn water_surface_elevation(&self) -> Result<Vec<f64>> {
        self.solver
            .water_surface_elevation()
            .map_err(|error| ModelError::Engine(error.to_string()))
    }

    /// Computes per-cell inundated area fraction in `[0.0, 1.0]` using subgrid curves when attached.
    pub fn wet_fraction(&self) -> Result<Vec<f64>> {
        self.solver
            .wet_fraction()
            .map_err(|error| ModelError::Engine(error.to_string()))
    }

    /// Builds a synthetic 5x5 closed-basin demonstration engine (60 s constant rain) without
    /// exposing `hydr` setup types to application callers.
    pub fn demo_closed_basin_60s() -> Result<Self> {
        crate::demo::build_closed_basin_60s_engine()
    }

    /// Resumes an engine from an exact binary checkpoint package under `forcing`.
    pub fn resume(package: &CheckpointPackage, forcing: ForcingSchedule) -> Result<Self> {
        let data = decode_snapshot(package)?;
        let observed_steps = data.accepted_steps;
        let solver = Solver::resume(reference_cpu_client(), &data, forcing)
            .map_err(|error| ModelError::Engine(error.to_string()))?;
        Ok(Self {
            solver,
            observed_steps,
        })
    }

    /// Resumes an engine from `package` using the forcing window retained in the checkpoint.
    pub fn resume_retained(package: &CheckpointPackage) -> Result<Self> {
        let data = decode_snapshot(package)?;
        let observed_steps = data.accepted_steps;
        let forcing = data.setup.forcing.clone();
        let solver = Solver::resume(reference_cpu_client(), &data, forcing)
            .map_err(|error| ModelError::Engine(error.to_string()))?;
        Ok(Self {
            solver,
            observed_steps,
        })
    }

    /// Advances toward `target_s` within `budget`.
    pub fn advance_to(&mut self, target_s: f64, budget: StepBudget) -> Result<AdvanceSummary> {
        let report = self
            .solver
            .advance_to(target_s, budget.max_steps)
            .map_err(|error| ModelError::Engine(error.to_string()))?;
        self.observed_steps += report.accepted_steps;
        Ok(map_advance_report(report))
    }

    /// Advances toward `target_s`, checking `token` and invoking `on_step` at accepted steps.
    pub fn advance_controlled<F>(
        &mut self,
        target_s: f64,
        budget: StepBudget,
        token: &CancellationToken,
        mut on_step: F,
    ) -> Result<AdvanceSummary>
    where
        F: FnMut(StepSummary),
    {
        let mut step_counter = self.observed_steps;
        let report = self
            .solver
            .advance_controlled(
                target_s,
                budget.max_steps,
                || token.is_cancelled(),
                |step, cells| {
                    step_counter += 1;
                    let max_depth_m = cells.iter().map(|cell| cell.h).fold(0.0, f64::max);
                    on_step(StepSummary {
                        step: step_counter,
                        start_s: step.start,
                        end_s: step.end,
                        residual_m3: step.residual,
                        max_depth_m,
                    });
                },
            )
            .map_err(|error| ModelError::Engine(error.to_string()))?;
        self.observed_steps = step_counter;
        Ok(map_advance_report(report))
    }

    /// Advances toward `target_s` and samples `probes` at every accepted step directly from
    /// accepted cell states without spatial interpolation.
    pub fn advance_with_probes<F>(
        &mut self,
        target_s: f64,
        budget: StepBudget,
        token: &CancellationToken,
        probes: &[LocationProbe],
        mut on_probes: F,
    ) -> Result<AdvanceSummary>
    where
        F: FnMut(StepSummary, &[ProbeSample]),
    {
        let domain = self.solver.domain().clone();
        let resolved: Vec<(&str, Option<usize>)> = probes
            .iter()
            .map(|probe| {
                (
                    probe.id.as_str(),
                    locate_active_cell(&domain, probe.x_m, probe.y_m),
                )
            })
            .collect();
        let mut step_counter = self.observed_steps;
        let mut samples = Vec::with_capacity(resolved.len());
        let report = self
            .solver
            .advance_controlled(
                target_s,
                budget.max_steps,
                || token.is_cancelled(),
                |step, cells| {
                    step_counter += 1;
                    let max_depth_m = cells.iter().map(|cell| cell.h).fold(0.0, f64::max);
                    samples.clear();
                    for &(id, cell_index) in &resolved {
                        let sample =
                            match cell_index.and_then(|idx| cells.get(idx).map(|c| (idx, c))) {
                                Some((idx, cell)) => sample_from_cell(&domain, idx, *cell),
                                None => CellSample::Unsupported,
                            };
                        samples.push(ProbeSample {
                            id: id.to_owned(),
                            time_s: step.end,
                            sample,
                        });
                    }
                    on_probes(
                        StepSummary {
                            step: step_counter,
                            start_s: step.start,
                            end_s: step.end,
                            residual_m3: step.residual,
                            max_depth_m,
                        },
                        &samples,
                    );
                },
            )
            .map_err(|error| ModelError::Engine(error.to_string()))?;
        self.observed_steps = step_counter;
        Ok(map_advance_report(report))
    }

    /// Splices future forcing onto accepted history without resetting state or ledgers.
    pub fn continue_with_forcing(&mut self, forcing: ForcingSchedule) -> Result<()> {
        self.solver
            .continue_with_forcing(forcing)
            .map_err(|error| ModelError::Engine(error.to_string()))
    }

    /// Updates the terrain bed elevation array in place while preserving `h`, `qx`, `qy`,
    /// soil state, and `WaterLedger` without resetting checkpoints.
    pub fn update_bed_in_place(&mut self, new_bed_m: &[f64]) -> Result<BedUpdateDiagnostics> {
        let old_bed = self.solver.domain().bed();
        if new_bed_m.len() != old_bed.len() {
            return Err(ModelError::InvalidInput(format!(
                "bed length mismatch: expected {}, got {}",
                old_bed.len(),
                new_bed_m.len()
            )));
        }
        if let Some((idx, val)) = new_bed_m
            .iter()
            .enumerate()
            .find(|(_, value)| !value.is_finite())
        {
            return Err(ModelError::InvalidInput(format!(
                "non-finite bed elevation {val} at cell {idx}"
            )));
        }

        let (dx, dy) = self.solver.domain().grid().spacing();
        let cell_area = dx * dy;
        let active = self.solver.domain().active();
        let gravity = self.solver.config().gravity;
        let cells_before = self.current_cells()?;

        let mut max_abs_bed_delta_m = 0.0_f64;
        let mut volume_before_m3 = 0.0_f64;
        let mut momentum_sq_before = 0.0_f64;
        let mut potential_energy_delta_j = 0.0_f64;
        let mut wet_cells_modified = 0_usize;

        for (idx, ((&old_z, &new_z), cell)) in old_bed
            .iter()
            .zip(new_bed_m.iter())
            .zip(cells_before.iter())
            .enumerate()
        {
            let dz = new_z - old_z;
            max_abs_bed_delta_m = max_abs_bed_delta_m.max(dz.abs());
            if !active.get(idx).copied().unwrap_or(false) {
                continue;
            }
            let vol = cell.h * cell_area;
            volume_before_m3 += vol;
            momentum_sq_before += cell.qx * cell.qx + cell.qy * cell.qy;
            if dz.abs() > 0.0 && cell.h > 0.0 {
                wet_cells_modified += 1;
            }
            potential_energy_delta_j += WATER_DENSITY_KG_M3 * gravity * vol * dz;
        }

        let updated = self
            .solver
            .coupling_with_bed(new_bed_m.to_vec())
            .map_err(|error| ModelError::Engine(error.to_string()))?;
        self.solver = updated;

        let cells_after = self.current_cells()?;
        let active_after = self.solver.domain().active();
        let mut volume_after_m3 = 0.0_f64;
        let mut momentum_sq_after = 0.0_f64;
        for (idx, cell) in cells_after.iter().enumerate() {
            if !active_after.get(idx).copied().unwrap_or(false) {
                continue;
            }
            volume_after_m3 += cell.h * cell_area;
            momentum_sq_after += cell.qx * cell.qx + cell.qy * cell.qy;
        }

        Ok(BedUpdateDiagnostics {
            max_abs_bed_delta_m,
            volume_before_m3,
            volume_after_m3,
            volume_delta_m3: volume_after_m3 - volume_before_m3,
            momentum_l2_before: momentum_sq_before.sqrt(),
            momentum_l2_after: momentum_sq_after.sqrt(),
            potential_energy_delta_j,
            wet_cells_modified,
        })
    }

    /// Applies one substep (`substep_index` in `0..schedule.substeps`) of a prescribed breach
    /// schedule to the active bed in place.
    ///
    /// Strictly requires `time_compression == 1.0` and rejects raising the bed (`delta_z_m > 0.0`)
    /// under standing water (`h >= 0.05 m`).
    pub fn apply_prescribed_breach_step(
        &mut self,
        schedule: &PrescribedBreachSchedule,
        substep_index: usize,
        time_compression: f64,
    ) -> Result<BedUpdateDiagnostics> {
        if !time_compression.is_finite() || (time_compression - 1.0).abs() > f64::EPSILON {
            return Err(ModelError::InvalidInput(format!(
                "prescribed breach requires time_compression == 1.0, got {time_compression}"
            )));
        }
        if !schedule.start_time_s.is_finite() || schedule.start_time_s < 0.0 {
            return Err(ModelError::InvalidInput(format!(
                "prescribed breach start_time_s must be finite and >= 0.0, got {}",
                schedule.start_time_s
            )));
        }
        if !schedule.duration_s.is_finite() || schedule.duration_s <= 0.0 {
            return Err(ModelError::InvalidInput(format!(
                "prescribed breach duration_s must be finite and > 0.0, got {}",
                schedule.duration_s
            )));
        }
        if schedule.substeps == 0 || substep_index >= schedule.substeps {
            return Err(ModelError::InvalidInput(format!(
                "invalid breach substep_index {substep_index} for substeps {}",
                schedule.substeps
            )));
        }
        if schedule.target_cells.is_empty() {
            return Err(ModelError::InvalidInput(
                "prescribed breach target_cells must not be empty".to_owned(),
            ));
        }

        let mut next_bed = self.solver.domain().bed().to_vec();
        let cells = self.current_cells()?;
        let substeps_f = schedule.substeps as f64;

        for &(cell_idx, total_delta_z_m) in &schedule.target_cells {
            if cell_idx >= next_bed.len() {
                return Err(ModelError::InvalidInput(format!(
                    "breach target cell index {cell_idx} out of bounds (len={})",
                    next_bed.len()
                )));
            }
            if !total_delta_z_m.is_finite() {
                return Err(ModelError::InvalidInput(format!(
                    "non-finite breach delta_z_m {total_delta_z_m} at cell {cell_idx}"
                )));
            }
            let step_delta_z_m = total_delta_z_m / substeps_f;
            if total_delta_z_m > 0.0 || step_delta_z_m > 0.0 {
                let depth_m = cells.get(cell_idx).map_or(0.0, |cell| cell.h);
                if depth_m >= STANDING_WATER_RAISE_GUARD_M {
                    return Err(ModelError::InvalidInput(format!(
                        "cannot raise bed (delta_z_m={total_delta_z_m}) at cell {cell_idx} under standing water (h={depth_m:.3} m >= {STANDING_WATER_RAISE_GUARD_M:.2} m)"
                    )));
                }
                if schedule.breach_kind == BreachMode::PrescribedBreach {
                    return Err(ModelError::InvalidInput(format!(
                        "prescribed breach requires delta_z_m <= 0.0 at cell {cell_idx}, got {total_delta_z_m}"
                    )));
                }
            }
            next_bed[cell_idx] += step_delta_z_m;
        }

        self.update_bed_in_place(&next_bed)
    }

    /// Captures an exact binary checkpoint package.
    pub fn checkpoint(&self) -> Result<CheckpointPackage> {
        let data = self
            .solver
            .snapshot()
            .data()
            .map_err(|error| ModelError::Checkpoint(error.to_string()))?;
        encode_snapshot(&data)
    }

    /// Restores an exact binary checkpoint package into this engine.
    pub fn restore(&mut self, package: &CheckpointPackage) -> Result<()> {
        let data = decode_snapshot(package)?;
        self.solver
            .restore_data(&data)
            .map_err(|error| ModelError::Checkpoint(error.to_string()))?;
        self.observed_steps = data.accepted_steps;
        Ok(())
    }

    /// Returns the accepted elapsed time in seconds.
    pub fn time_s(&self) -> f64 {
        self.solver.time()
    }

    /// Returns the cumulative water budget under the solver's configured tolerances.
    pub fn water_budget(&self) -> WaterBudget {
        map_water_budget(self.solver.ledger(), self.solver.config())
    }

    pub(crate) fn domain(&self) -> &Domain {
        self.solver.domain()
    }

    /// Returns the current water depth (`m`) for every grid cell in row-major order.
    pub fn current_depths_m(&self) -> Result<Vec<f64>> {
        self.solver
            .state()
            .map(|flow| flow.cells().iter().map(|cell| cell.h).collect())
            .map_err(|error| ModelError::Engine(error.to_string()))
    }

    pub(crate) fn current_cells(&self) -> Result<Vec<hydr::model::CellState>> {
        self.solver
            .state()
            .map(|flow| flow.cells().to_vec())
            .map_err(|error| ModelError::Engine(error.to_string()))
    }

    pub(crate) fn advance_raw_steps<F>(
        &mut self,
        target_s: f64,
        budget: StepBudget,
        token: &CancellationToken,
        mut on_step: F,
    ) -> Result<AdvanceSummary>
    where
        F: FnMut(f64, &[hydr::model::CellState]),
    {
        let mut step_counter = self.observed_steps;
        let report = self
            .solver
            .advance_controlled(
                target_s,
                budget.max_steps,
                || token.is_cancelled(),
                |step, cells| {
                    step_counter += 1;
                    on_step(step.end, cells);
                },
            )
            .map_err(|error| ModelError::Engine(error.to_string()))?;
        self.observed_steps = step_counter;
        Ok(map_advance_report(report))
    }

    /// Queries the containing cell at projected `(x_m, y_m)` without interpolation.
    pub fn cell_at(&self, x_m: f64, y_m: f64) -> Result<CellSample> {
        let sample = self
            .solver
            .cell_at(x_m, y_m)
            .map_err(|error| ModelError::Engine(error.to_string()))?;
        Ok(match sample {
            CellResult::Unsupported => CellSample::Unsupported,
            CellResult::Dry => CellSample::Dry,
            CellResult::Wet {
                depth,
                elevation,
                velocity,
                ..
            } => CellSample::Wet {
                depth_m: depth,
                water_elevation_m: elevation,
                velocity_x_m_s: velocity[0],
                velocity_y_m_s: velocity[1],
            },
        })
    }
}

/// Checks whether a water-volume balance `residual_m3` is within scale- and precision-aware bounds:
/// `|residual_m3| <= max(abs_tol_m3, rel_tol * |throughput_m3|)`.
pub fn check_volume_conservation(
    residual_m3: f64,
    throughput_m3: f64,
    abs_tol_m3: f64,
    rel_tol: f64,
) -> bool {
    residual_m3.is_finite()
        && throughput_m3.is_finite()
        && abs_tol_m3.is_finite()
        && rel_tol.is_finite()
        && abs_tol_m3 >= 0.0
        && rel_tol >= 0.0
        && residual_m3.abs() <= abs_tol_m3.max(rel_tol * throughput_m3.abs())
}

fn locate_active_cell(domain: &Domain, x_m: f64, y_m: f64) -> Option<usize> {
    let [ox, oy] = domain.reference().origin();
    let (dx, dy) = domain.grid().spacing();
    let (nx, ny) = domain.grid().dimensions();
    let column = (x_m - ox) / dx;
    let row = (y_m - oy) / dy;
    if !column.is_finite()
        || !row.is_finite()
        || column < 0.0
        || row < 0.0
        || column >= nx as f64
        || row >= ny as f64
    {
        return None;
    }
    let index = row.floor() as usize * nx + column.floor() as usize;
    domain
        .active()
        .get(index)
        .copied()
        .unwrap_or(false)
        .then_some(index)
}

fn sample_from_cell(domain: &Domain, index: usize, cell: CellState) -> CellSample {
    if cell.h == 0.0 {
        return CellSample::Dry;
    }
    let bed = domain.bed().get(index).copied().unwrap_or(0.0);
    CellSample::Wet {
        depth_m: cell.h,
        water_elevation_m: bed + cell.h,
        velocity_x_m_s: cell.qx / cell.h,
        velocity_y_m_s: cell.qy / cell.h,
    }
}

fn map_advance_report(report: AdvanceReport) -> AdvanceSummary {
    let outcome = match report.status {
        AdvanceStatus::ReachedTarget => AdvanceOutcome::ReachedTarget,
        AdvanceStatus::Cancelled => AdvanceOutcome::Cancelled,
        AdvanceStatus::StepLimit => AdvanceOutcome::StepBudgetExhausted,
    };
    AdvanceSummary {
        outcome,
        accepted_time_s: report.accepted_time,
        steps_taken: report.accepted_steps,
    }
}

fn map_water_budget(ledger: &WaterLedger, config: &SolverConfig) -> WaterBudget {
    let scale = [
        ledger.storage,
        ledger.rain,
        ledger.withdrawal,
        ledger.infiltration,
        ledger.evaporation,
        ledger.water_adjustment.abs(),
        ledger.boundary_in,
        ledger.boundary_out,
        ledger.baseflow_in_m3,
    ]
    .into_iter()
    .fold(ledger.initial_storage.max(1.0), f64::max);

    WaterBudget {
        storage_change_m3: ledger.storage - ledger.initial_storage,
        inputs_m3: ledger.rain + ledger.boundary_in + ledger.baseflow_in_m3,
        outputs_m3: ledger.boundary_out
            + ledger.withdrawal
            + ledger.infiltration
            + ledger.evaporation,
        adjustment_m3: ledger.water_adjustment,
        residual_m3: ledger.residual,
        residual_bound_m3: config.volume_absolute + config.volume_relative * scale,
        adjustment_used_m3: ledger.water_adjustment_abs_bound,
        adjustment_limit_m3: config.max_cumulative_water_adjustment_m3,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hydr::model::FlowState;
    use hydr::soil::{LandModel, SoilState};
    use hydr::solver::{BoundaryConditions, ForcingInterval};

    fn build_impounded_levee_engine() -> Result<SurfaceEngine> {
        // 5x3 grid: columns 0..=1 impounded at h=1.5 m (bed=0.0), column 2 levee crest (bed=2.5, h=0.0),
        // columns 3..=4 dry floodplain (bed=0.0, h=0.0).
        let cols = 5;
        let rows = 3;
        let grid = CartesianGrid::new(cols, rows, 10.0, 10.0)
            .map_err(|e| ModelError::InvalidInput(e.to_string()))?;
        let n = grid.cell_count();
        let mut bed = vec![0.0; n];
        let mut cells = vec![
            CellState {
                h: 0.0,
                qx: 0.0,
                qy: 0.0,
            };
            n
        ];
        for r in 0..rows {
            for c in 0..cols {
                let idx = r * cols + c;
                if c <= 1 {
                    cells[idx].h = 1.5;
                } else if c == 2 {
                    bed[idx] = 2.5;
                }
            }
        }
        let reference = HydrSpatialReference::new(
            "synthetic metric plane".to_owned(),
            "synthetic datum".to_owned(),
            [0.0, 0.0],
        )
        .map_err(|e| ModelError::InvalidInput(e.to_string()))?;
        let domain = Domain::new(grid, bed, vec![0.03; n], vec![true; n], reference)
            .map_err(|e| ModelError::InvalidInput(e.to_string()))?;
        let land = LandModel::impervious(&domain);
        let soil =
            SoilState::initialized(&land).map_err(|e| ModelError::InvalidInput(e.to_string()))?;
        let flow =
            FlowState::new(&domain, cells).map_err(|e| ModelError::InvalidInput(e.to_string()))?;
        let boundaries = BoundaryConditions::impermeable_walls();
        let forcing = ForcingSchedule::new(
            &domain,
            &boundaries,
            vec![ForcingInterval {
                start: 0.0,
                end: 120.0,
                rain: vec![0.0; n],
                potential_evaporation: vec![0.0; n],
                withdrawal: vec![0.0; n],
                boundaries: Vec::new(),
            }],
        )
        .map_err(|e| ModelError::InvalidInput(e.to_string()))?;
        let setup = SolverSetup {
            domain,
            land,
            boundaries,
            forcing,
            config: SolverConfig::default(),
        };
        let initial = InitialState {
            time: 0.0,
            flow,
            soil,
        };
        SurfaceEngine::new(setup, initial)
    }

    #[test]
    fn prescribed_breach_conserves_volume_and_spills_impounded_water() -> Result<()> {
        let mut engine = build_impounded_levee_engine()?;
        engine.advance_to(2.0, StepBudget { max_steps: 500 })?;

        // Before breach, floodplain column 3 must stay dry behind the 2.5 m levee.
        let depths_before = engine.current_depths_m()?;
        assert!(depths_before[1 * 5 + 3] < 1e-6);

        let schedule = PrescribedBreachSchedule {
            breach_kind: BreachMode::PrescribedBreach,
            start_time_s: 2.0,
            duration_s: 4.0,
            substeps: 2,
            target_cells: vec![(1 * 5 + 2, -2.5)],
        };

        for substep in 0..schedule.substeps {
            let diag = engine.apply_prescribed_breach_step(&schedule, substep, 1.0)?;
            assert!(
                diag.volume_delta_m3.abs() <= 1e-6,
                "volume_delta_m3={} exceeded 1e-6",
                diag.volume_delta_m3
            );
            assert!(diag.momentum_l2_before.is_finite());
            assert!(diag.momentum_l2_after.is_finite());
            assert!(diag.potential_energy_delta_j.is_finite());
            assert!((diag.max_abs_bed_delta_m - 1.25).abs() <= 1e-12);
        }

        // Advance after breach: impounded water must spill into floodplain column 3.
        engine.advance_to(25.0, StepBudget { max_steps: 5_000 })?;
        let depths_after = engine.current_depths_m()?;
        assert!(
            depths_after[1 * 5 + 3] > 0.05,
            "expected impounded water to spill through breach, got h={}",
            depths_after[1 * 5 + 3]
        );
        let budget = engine.water_budget();
        assert!(budget.residual_m3.abs() <= budget.residual_bound_m3);
        Ok(())
    }

    #[test]
    fn raising_bed_under_standing_water_is_rejected() -> Result<()> {
        let mut engine = build_impounded_levee_engine()?;
        // Cell (row=1, col=1) has standing water h = 1.5 m >= 0.05 m.
        let schedule = PrescribedBreachSchedule {
            breach_kind: BreachMode::StaticIntervention,
            start_time_s: 0.0,
            duration_s: 1.0,
            substeps: 1,
            target_cells: vec![(1 * 5 + 1, 0.5)],
        };
        let err = engine.apply_prescribed_breach_step(&schedule, 0, 1.0);
        assert!(err.is_err());
        if let Err(ModelError::InvalidInput(msg)) = err {
            assert!(
                msg.contains("standing water"),
                "expected standing water error message, got: {msg}"
            );
        } else {
            return Err(ModelError::InvalidInput(
                "expected InvalidInput error for raising bed under standing water".to_owned(),
            ));
        }

        // Non-unit time compression must also be rejected.
        let valid_breach = PrescribedBreachSchedule {
            breach_kind: BreachMode::PrescribedBreach,
            start_time_s: 0.0,
            duration_s: 1.0,
            substeps: 1,
            target_cells: vec![(1 * 5 + 2, -1.0)],
        };
        assert!(
            engine
                .apply_prescribed_breach_step(&valid_breach, 0, 2.0)
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn update_bed_in_place_rejects_length_mismatch_and_non_finite() -> Result<()> {
        let mut engine = build_impounded_levee_engine()?;
        assert!(engine.update_bed_in_place(&[0.0; 3]).is_err());
        let mut bad_bed = vec![0.0; 15];
        bad_bed[4] = f64::NAN;
        assert!(engine.update_bed_in_place(&bad_bed).is_err());
        Ok(())
    }
}
