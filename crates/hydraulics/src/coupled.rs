//! Coupled 2D surface + 1D channel/pool coordinator adapter over `hydr::coupling::SurfaceChannelBatch`.

use arus_geo::TerrainGrid;
use arus_jobs::{CancellationToken, StepBudget};
use arus_model_api::{AdvanceOutcome, AdvanceSummary, CellSample, ModelError, Result, WaterBudget};
use hydr::coupling::{
    RiverAquiferCoupler, RiverAquiferLedger, RiverAquiferLink, RiverAquiferSnapshotData,
    RiverAquiferTransfer, SurfaceChannelBatch, SurfaceChannelForcingInterval,
    SurfaceChannelInitialState, SurfaceChannelLinkLedger, SurfaceChannelSetup,
    SurfaceChannelWaterBalance,
};
use hydr::solver::{CellResult, GroundwaterConfig, RootZoneConfig, UnconfinedAquifer};
use serde::{Deserialize, Serialize};

use crate::runtime::{ReferenceRuntime, reference_cpu_client};
use crate::spec::GroundwaterSpec;
use crate::surface::domain_from_terrain;

/// Lifetime directional bank-weir exchange through one surface-channel link.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BankExchangeSummary {
    pub link_id: String,
    pub surface_to_channel_m3: f64,
    pub channel_to_surface_m3: f64,
    pub roundoff_bound_m3: f64,
}

/// Deterministic CPU `F64` coupled 2D surface + 1D channel engine wrapping `SurfaceChannelBatch`.
pub struct CoupledSurfaceChannelEngine {
    batch: SurfaceChannelBatch<ReferenceRuntime>,
}

impl CoupledSurfaceChannelEngine {
    /// Checks `setup` and `initial` and builds every child on the CPU `F64` reference client.
    pub fn new(setup: SurfaceChannelSetup, initial: SurfaceChannelInitialState) -> Result<Self> {
        let batch = SurfaceChannelBatch::new(reference_cpu_client(), setup, initial)
            .map_err(|error| ModelError::Engine(error.to_string()))?;
        Ok(Self { batch })
    }

    /// Advances the coupled system toward `target_s`, committing each accepted common interval
    /// atomically and checking `token` between steps.
    pub fn advance_to<F>(
        &mut self,
        target_s: f64,
        budget: StepBudget,
        token: &CancellationToken,
        mut forcing_for: F,
    ) -> Result<AdvanceSummary>
    where
        F: FnMut(f64, f64) -> SurfaceChannelForcingInterval,
    {
        if !target_s.is_finite() || target_s < self.batch.time() {
            return Err(ModelError::InvalidInput(format!(
                "target_s={target_s} is invalid for current time {} s",
                self.batch.time()
            )));
        }
        let mut steps_taken = 0_usize;
        while self.batch.time() < target_s {
            if token.is_cancelled() {
                return Ok(AdvanceSummary {
                    outcome: AdvanceOutcome::Cancelled,
                    accepted_time_s: self.batch.time(),
                    steps_taken,
                });
            }
            if steps_taken >= budget.max_steps {
                return Ok(AdvanceSummary {
                    outcome: AdvanceOutcome::StepBudgetExhausted,
                    accepted_time_s: self.batch.time(),
                    steps_taken,
                });
            }
            let start_s = self.batch.time();
            let forcing = forcing_for(start_s, target_s);
            let trial = self
                .batch
                .trial_to(target_s, &forcing)
                .map_err(|error| ModelError::Engine(error.to_string()))?;
            self.batch = trial.into_next();
            steps_taken += 1;
        }
        Ok(AdvanceSummary {
            outcome: AdvanceOutcome::ReachedTarget,
            accepted_time_s: self.batch.time(),
            steps_taken,
        })
    }

    /// Returns the common accepted elapsed time in seconds.
    pub fn time_s(&self) -> f64 {
        self.batch.time()
    }

    /// Returns total accepted common intervals.
    pub fn accepted_steps(&self) -> usize {
        self.batch.accepted_steps()
    }

    /// Projects the composite system water budget across surface, reaches, pools, and runoff.
    pub fn water_budget(&self) -> Result<WaterBudget> {
        let balance = self
            .batch
            .ledger()
            .map_err(|error| ModelError::Engine(error.to_string()))?;
        Ok(map_coupled_balance(&balance, &self.batch))
    }

    /// Projects lifetime directional exchange totals for each bank link.
    pub fn link_ledgers(&self) -> Result<Vec<BankExchangeSummary>> {
        let ledgers = self
            .batch
            .link_ledgers()
            .map_err(|error| ModelError::Engine(error.to_string()))?;
        Ok(ledgers.into_iter().map(map_link_ledger).collect())
    }

    /// Queries the coupled 2D surface cell at projected `(x_m, y_m)` without interpolation.
    pub fn surface_cell_at(&self, x_m: f64, y_m: f64) -> Result<CellSample> {
        let sample = self
            .batch
            .surface()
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

fn map_link_ledger(ledger: SurfaceChannelLinkLedger) -> BankExchangeSummary {
    BankExchangeSummary {
        link_id: ledger.link_id,
        surface_to_channel_m3: ledger.surface_to_channel_m3,
        channel_to_surface_m3: ledger.channel_to_surface_m3,
        roundoff_bound_m3: ledger.roundoff_bound_m3,
    }
}

fn map_coupled_balance(
    balance: &SurfaceChannelWaterBalance,
    batch: &SurfaceChannelBatch<ReferenceRuntime>,
) -> WaterBudget {
    let surface_ledger = batch.surface().ledger();
    let surface_config = batch.surface().config();
    WaterBudget {
        storage_change_m3: balance.storage_m3 - balance.initial_storage_m3,
        inputs_m3: balance.external_in_m3,
        outputs_m3: balance.external_out_m3,
        adjustment_m3: balance.water_adjustment_m3,
        residual_m3: balance.residual_m3,
        residual_bound_m3: balance.bound_m3,
        adjustment_used_m3: surface_ledger.water_adjustment_abs_bound,
        adjustment_limit_m3: surface_config.max_cumulative_water_adjustment_m3,
    }
}

/// Serializable river-aquifer link specification connecting one 2D aquifer cell to one 1D channel cell.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RiverAquiferLinkSpec {
    pub id: String,
    pub aquifer_cell: usize,
    pub reach_index: usize,
    pub channel_cell: usize,
    pub riverbed_elevation_m: f64,
    pub conductance_m2_per_s: f64,
}

/// Cumulative directional river-aquifer exchange summary for one link.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RiverAquiferExchangeSummary {
    pub link_id: String,
    pub groundwater_to_river_m3: f64,
    pub river_to_groundwater_m3: f64,
}

/// Adapter over `hydr::coupling::RiverAquiferCoupler` for conservative bidirectional
/// river-aquifer exchange across gaining, connected losing, and disconnected losing reaches.
pub struct RiverAquiferEngine {
    coupler: RiverAquiferCoupler,
}

impl RiverAquiferEngine {
    /// Constructs a checked river-aquifer exchange engine from terrain, groundwater spec, and links.
    pub fn new(
        terrain: &TerrainGrid,
        spec: &GroundwaterSpec,
        links: Vec<RiverAquiferLinkSpec>,
    ) -> Result<Self> {
        let grid = terrain.grid();
        let n = terrain.cells().len();
        let domain = domain_from_terrain(terrain, vec![0.04; n])?;
        let root_zone = spec.root_zone.as_ref().map(|rz| RootZoneConfig {
            root_depth_m: rz.root_depth_m.clone(),
            porosity: rz.porosity.clone(),
            field_capacity: rz.field_capacity.clone(),
            wilting_point: rz.wilting_point.clone(),
            percolation_k_m_per_s: rz.percolation_k_m_per_s.clone(),
            percolation_exponent: rz.percolation_exponent,
            initial_moisture_m: rz.initial_moisture_m.clone(),
        });
        let aquifer = UnconfinedAquifer::new(
            &domain,
            GroundwaterConfig {
                aquifer_bottom_m: spec.aquifer_bottom_m.clone(),
                specific_yield: spec.specific_yield.clone(),
                hydraulic_conductivity_m_per_s: spec.hydraulic_conductivity_m_per_s.clone(),
                surface_leakance_per_s: spec.surface_leakance_per_s.clone(),
                recharge_fraction: spec.recharge_fraction,
                initial_head_m: spec.initial_head_m.clone(),
                constant_head_m: spec.constant_head_m.clone(),
                allow_losing_seepage: spec.allow_losing_seepage,
                root_zone,
                step_interval_s: spec.step_interval_s,
            },
        )
        .map_err(|error| ModelError::InvalidInput(error.to_string()))?;
        let capacity_m: Vec<f64> = domain
            .bed()
            .iter()
            .zip(&spec.aquifer_bottom_m)
            .zip(&spec.specific_yield)
            .map(|((&bed, &zb), &sy)| (sy * (bed - zb)).max(0.0))
            .collect();
        let hydr_links: Vec<RiverAquiferLink> = links
            .into_iter()
            .map(|l| RiverAquiferLink {
                id: l.id,
                aquifer_cell: l.aquifer_cell,
                reach_index: l.reach_index,
                channel_cell: l.channel_cell,
                riverbed_elevation_m: l.riverbed_elevation_m,
                conductance_m2_per_s: l.conductance_m2_per_s,
            })
            .collect();
        let coupler = RiverAquiferCoupler::new(
            aquifer,
            grid.dx_m * grid.dy_m,
            capacity_m,
            hydr_links,
        )
        .map_err(|error| ModelError::InvalidInput(error.to_string()))?;
        Ok(Self { coupler })
    }

    /// Executes one conservative bidirectional river-aquifer exchange step over `dt_s`.
    pub fn exchange_step(
        &mut self,
        river_stages_m: &[f64],
        river_available_volumes_m3: &[f64],
        dt_s: f64,
    ) -> Result<Vec<RiverAquiferTransfer>> {
        self.coupler
            .exchange_step(river_stages_m, river_available_volumes_m3, dt_s)
            .map_err(|error| ModelError::Engine(error.to_string()))
    }

    /// Returns per-cell groundwater hydraulic head in metres.
    pub fn aquifer_head_m(&self) -> Vec<f64> {
        self.coupler.aquifer_head_m()
    }

    /// Returns per-cell equivalent groundwater storage in metres.
    pub fn aquifer_storage_m(&self) -> &[f64] {
        self.coupler.aquifer_storage_m()
    }

    /// Returns cumulative directional exchange summaries per link.
    pub fn link_ledgers(&self) -> Vec<RiverAquiferExchangeSummary> {
        self.coupler
            .link_ledgers()
            .iter()
            .map(|l: &RiverAquiferLedger| RiverAquiferExchangeSummary {
                link_id: l.link_id.clone(),
                groundwater_to_river_m3: l.groundwater_to_river_m3,
                river_to_groundwater_m3: l.river_to_groundwater_m3,
            })
            .collect()
    }

    /// Captures checkpoint state for persistence.
    pub fn snapshot_data(&self) -> RiverAquiferSnapshotData {
        self.coupler.snapshot_data()
    }

    /// Restores checkpoint state.
    pub fn restore_data(&mut self, data: &RiverAquiferSnapshotData) -> Result<()> {
        self.coupler
            .restore_data(data)
            .map_err(|error| ModelError::Checkpoint(error.to_string()))
    }
}

pub use hydr::coupling::RiverAquiferRegime as ExchangeRegime;
