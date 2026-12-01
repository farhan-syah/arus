//! Conservative coarse-to-fine 1D-to-2D inflow hydrograph `Q(t)` boundary coupling.

use std::collections::HashSet;

use arus_model_api::{ModelError, Result};
use serde::{Deserialize, Serialize};

/// Verified fine-grid channel entry cell receiving part of an upstream 1D inflow hydrograph.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct EntryCell {
    /// Row-major cell index on the fine 2D hydraulic grid.
    pub cell_index: usize,
    /// Effective flow depth (`m`) above the channel bed at this entry cell (`>= 0.0`).
    pub effective_depth_m: f64,
    /// Wetted width fraction in `(0.0, 1.0]` for this cell.
    #[serde(default = "default_wetted_fraction")]
    pub wetted_fraction: f64,
}

const fn default_wetted_fraction() -> f64 {
    1.0
}

/// Specification for conservatively distributing an upstream 1D river discharge `Q(t)`
/// across verified fine-grid 2D channel entry cells.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InflowCouplingSpec {
    /// Identifier of the upstream 1D reach or boundary inflow source.
    pub reach_id: String,
    /// Fine-grid cell spacing in metres (`> 0.0`).
    pub dx_m: f64,
    /// Verified fine-grid channel entry cells receiving the inflow.
    pub entry_cells: Vec<EntryCell>,
}

impl InflowCouplingSpec {
    /// Distributes `discharge_m3_s` conservatively across `self.entry_cells`.
    pub fn distribute(&self, discharge_m3_s: f64) -> Result<Vec<(usize, f64)>> {
        distribute_inflow_hydrograph_q(discharge_m3_s, &self.entry_cells, self.dx_m)
    }
}

/// Distributes an upstream 1D river discharge `discharge_m3_s` (`m^3/s`) conservatively across
/// fine-grid channel `entry_cells` weighted by Manning conveyance (`wetted_fraction * h_eff^(5/3)`),
/// falling back to equal-width wetted-fraction weighting when all entry cells are dry.
///
/// Guarantees `|sum(cell_flux_m3_s) - discharge_m3_s| <= 1e-9 * discharge_m3_s.abs()`.
pub fn distribute_inflow_hydrograph_q(
    discharge_m3_s: f64,
    entry_cells: &[EntryCell],
    dx_m: f64,
) -> Result<Vec<(usize, f64)>> {
    if !dx_m.is_finite() || dx_m <= 0.0 {
        return Err(ModelError::InvalidInput(format!(
            "inflow coupling dx_m must be finite and > 0.0, got {dx_m}"
        )));
    }
    if entry_cells.is_empty() {
        return Err(ModelError::InvalidInput(
            "inflow coupling entry_cells must not be empty".to_owned(),
        ));
    }
    if !discharge_m3_s.is_finite() || discharge_m3_s < 0.0 {
        return Err(ModelError::InvalidInput(format!(
            "inflow coupling discharge_m3_s must be finite and >= 0.0, got {discharge_m3_s}"
        )));
    }

    let mut seen = HashSet::with_capacity(entry_cells.len());
    for cell in entry_cells {
        if !seen.insert(cell.cell_index) {
            return Err(ModelError::InvalidInput(format!(
                "duplicate entry cell_index {} in inflow coupling spec",
                cell.cell_index
            )));
        }
        if !cell.effective_depth_m.is_finite() || cell.effective_depth_m < 0.0 {
            return Err(ModelError::InvalidInput(format!(
                "entry cell {} effective_depth_m must be finite and >= 0.0, got {}",
                cell.cell_index, cell.effective_depth_m
            )));
        }
        if !cell.wetted_fraction.is_finite()
            || cell.wetted_fraction <= 0.0
            || cell.wetted_fraction > 1.0
        {
            return Err(ModelError::InvalidInput(format!(
                "entry cell {} wetted_fraction must be in (0.0, 1.0], got {}",
                cell.cell_index, cell.wetted_fraction
            )));
        }
    }

    if discharge_m3_s == 0.0 {
        return Ok(entry_cells.iter().map(|c| (c.cell_index, 0.0)).collect());
    }

    // Manning wide-channel conveyance weight per cell: K_i ~ (dx_m * wetted_fraction) * h_eff^(5/3).
    // Constant dx_m cancels in the normalized ratio, while dx_m is validated above.
    const MANNING_DEPTH_EXPONENT: f64 = 5.0 / 3.0;
    let conveyance_weights: Vec<f64> = entry_cells
        .iter()
        .map(|cell| {
            let width_m = dx_m * cell.wetted_fraction;
            if cell.effective_depth_m > 0.0 {
                width_m * cell.effective_depth_m.powf(MANNING_DEPTH_EXPONENT)
            } else {
                0.0
            }
        })
        .collect();
    let total_conveyance: f64 = conveyance_weights.iter().sum();

    let (weights, total_weight) = if total_conveyance > 0.0 && total_conveyance.is_finite() {
        (conveyance_weights, total_conveyance)
    } else {
        let width_weights: Vec<f64> = entry_cells
            .iter()
            .map(|cell| dx_m * cell.wetted_fraction)
            .collect();
        let total_width: f64 = width_weights.iter().sum();
        if !total_width.is_finite() || total_width <= 0.0 {
            return Err(ModelError::InvalidInput(
                "inflow coupling total wetted width must be finite and positive".to_owned(),
            ));
        }
        (width_weights, total_width)
    };

    let mut out: Vec<(usize, f64)> = Vec::with_capacity(entry_cells.len());
    let mut max_weight_idx = 0_usize;
    let mut max_weight = -1.0_f64;
    let mut running_sum = 0.0_f64;

    for (i, (cell, &w)) in entry_cells.iter().zip(weights.iter()).enumerate() {
        let flux = discharge_m3_s * (w / total_weight);
        if w > max_weight {
            max_weight = w;
            max_weight_idx = i;
        }
        running_sum += flux;
        out.push((cell.cell_index, flux));
    }

    // Close any IEEE-754 rounding residual on the dominant conveyance cell so conservation is exact.
    let residual = discharge_m3_s - running_sum;
    if let Some((_, dominant_flux)) = out.get_mut(max_weight_idx) {
        *dominant_flux = (*dominant_flux + residual).max(0.0);
    }

    let final_sum: f64 = out.iter().map(|(_, q)| *q).sum();
    let tol = 1e-9 * discharge_m3_s.abs();
    if (final_sum - discharge_m3_s).abs() > tol {
        return Err(ModelError::Engine(format!(
            "inflow coupling flux conservation violated: sum={final_sum}, target={discharge_m3_s}"
        )));
    }

    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uneven_cross_section_conserves_flux_by_conveyance() -> Result<()> {
        // Uneven channel cross-section: shallow left bank, deep thalweg, moderate right bank.
        let spec = InflowCouplingSpec {
            reach_id: "mainstem-inlet".to_owned(),
            dx_m: 10.0,
            entry_cells: vec![
                EntryCell {
                    cell_index: 10,
                    effective_depth_m: 0.4,
                    wetted_fraction: 0.5,
                },
                EntryCell {
                    cell_index: 11,
                    effective_depth_m: 3.2,
                    wetted_fraction: 1.0,
                },
                EntryCell {
                    cell_index: 12,
                    effective_depth_m: 1.5,
                    wetted_fraction: 0.8,
                },
                EntryCell {
                    cell_index: 13,
                    effective_depth_m: 0.0,
                    wetted_fraction: 0.25,
                },
            ],
        };

        let q_total = 1_234.567_89;
        let distributed = spec.distribute(q_total)?;
        assert_eq!(distributed.len(), 4);

        let sum: f64 = distributed.iter().map(|(_, q)| *q).sum();
        assert!(
            (sum - q_total).abs() <= 1e-9 * q_total.abs(),
            "sum={sum} differed from Q={q_total}"
        );

        // Deep thalweg (cell 11) must receive strictly more flux than shallower cells.
        assert!(distributed[1].1 > distributed[2].1);
        assert!(distributed[2].1 > distributed[0].1);
        // Dry overbank cell receives 0 when wet channel conveyance is positive.
        assert_eq!(distributed[3].1, 0.0);

        // Check exact conveyance ratio between thalweg (11) and right bank (12).
        let expected_ratio = (1.0 * 3.2_f64.powf(5.0 / 3.0)) / (0.8 * 1.5_f64.powf(5.0 / 3.0));
        let actual_ratio = distributed[1].1 / distributed[2].1;
        assert!((actual_ratio - expected_ratio).abs() <= 1e-9);
        Ok(())
    }

    #[test]
    fn dry_cross_section_falls_back_to_wetted_fraction_and_conserves_flux() -> Result<()> {
        let cells = vec![
            EntryCell {
                cell_index: 0,
                effective_depth_m: 0.0,
                wetted_fraction: 0.25,
            },
            EntryCell {
                cell_index: 1,
                effective_depth_m: 0.0,
                wetted_fraction: 0.75,
            },
        ];
        let q = 400.0;
        let out = distribute_inflow_hydrograph_q(q, &cells, 15.0)?;
        let sum: f64 = out.iter().map(|(_, f)| *f).sum();
        assert!((sum - q).abs() <= 1e-9 * q);
        assert!((out[0].1 - 100.0).abs() <= 1e-9);
        assert!((out[1].1 - 300.0).abs() <= 1e-9);
        Ok(())
    }

    #[test]
    fn zero_discharge_and_invalid_inputs_are_handled() -> Result<()> {
        let cells = vec![EntryCell {
            cell_index: 5,
            effective_depth_m: 1.0,
            wetted_fraction: 1.0,
        }];
        let zero = distribute_inflow_hydrograph_q(0.0, &cells, 10.0)?;
        assert_eq!(zero, vec![(5, 0.0)]);

        assert!(distribute_inflow_hydrograph_q(10.0, &cells, 0.0).is_err());
        assert!(distribute_inflow_hydrograph_q(10.0, &cells, -5.0).is_err());
        assert!(distribute_inflow_hydrograph_q(10.0, &cells, f64::NAN).is_err());
        assert!(distribute_inflow_hydrograph_q(10.0, &[], 10.0).is_err());
        assert!(distribute_inflow_hydrograph_q(-1.0, &cells, 10.0).is_err());
        assert!(distribute_inflow_hydrograph_q(f64::INFINITY, &cells, 10.0).is_err());

        let dup = vec![
            EntryCell {
                cell_index: 5,
                effective_depth_m: 1.0,
                wetted_fraction: 1.0,
            },
            EntryCell {
                cell_index: 5,
                effective_depth_m: 2.0,
                wetted_fraction: 1.0,
            },
        ];
        assert!(distribute_inflow_hydrograph_q(10.0, &dup, 10.0).is_err());
        Ok(())
    }
}
