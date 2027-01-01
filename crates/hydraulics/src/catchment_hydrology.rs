//! Continuous catchment hydrology and reduced-order tributary routing.
//!
//! Tracks interception, surface depression storage, Green-Ampt infiltration, root-zone
//! soil water balance, groundwater recharge and baseflow, hillslope travel-time lag,
//! and reduced-order tributary storage with exact control-volume mass conservation.

use serde::{Deserialize, Serialize};

/// Canonical destination receiving incremental runoff from a catchment unit.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RunoffDestination {
    HydraulicCell { branch: usize, cell: usize },
    ReducedTributary { tributary: String },
    UrbanDrainage { network: String },
    DirectCoastalDrainage,
    ExternalDomain,
    Unresolved,
}

/// Exact analytical step for a single linear reservoir `dS/dt = I - S/K`.
///
/// Returns `(next_storage_m3, outflow_volume_m3)`.
#[inline]
pub fn step_linear_reservoir(storage_m3: f64, inflow_m3_per_s: f64, k_s: f64, dt_s: f64) -> (f64, f64) {
    let s0 = storage_m3.max(0.0);
    let inp = inflow_m3_per_s.max(0.0);
    let dt = dt_s.max(0.0);
    if dt == 0.0 {
        return (s0, 0.0);
    }
    if !k_s.is_finite() || k_s <= 1e-9 {
        return (0.0, s0 + inp * dt);
    }
    let decay = (-dt / k_s).exp();
    let s1 = (s0 * decay + k_s * inp * (1.0 - decay)).max(0.0);
    let v_out = (s0 + inp * dt - s1).max(0.0);
    (s1, v_out)
}

/// Exact step for an N-reservoir Nash cascade sharing per-reservoir residence time `k_s`.
///
/// Returns `outflow_volume_m3` while updating `storages_m3` in place.
pub fn step_nash_cascade(
    storages_m3: &mut [f64],
    inflow_m3_per_s: f64,
    k_s: f64,
    dt_s: f64,
) -> f64 {
    let dt = dt_s.max(0.0);
    if storages_m3.is_empty() || dt == 0.0 {
        return inflow_m3_per_s.max(0.0) * dt;
    }
    let mut cur_rate = inflow_m3_per_s.max(0.0);
    let mut out_vol = 0.0_f64;
    for slot in storages_m3.iter_mut() {
        let (s1, v_out) = step_linear_reservoir(*slot, cur_rate, k_s, dt);
        *slot = s1;
        out_vol = v_out;
        cur_rate = v_out / dt;
    }
    out_vol
}

/// Conservative single-step Muskingum-Cunge reduced-order channel reach update.
///
/// Returns `(next_outflow_m3_per_s, next_storage_m3, outflow_volume_m3)`.
#[inline]
pub fn step_muskingum_cunge(
    prev_inflow: f64,
    cur_inflow: f64,
    prev_outflow: f64,
    storage_m3: f64,
    k_s: f64,
    x: f64,
    dt_s: f64,
) -> (f64, f64, f64) {
    let dt = dt_s.max(0.0);
    if dt == 0.0 {
        return (prev_outflow.max(0.0), storage_m3.max(0.0), 0.0);
    }
    let x_c = x.clamp(0.0, 0.45);
    let k = k_s.max(dt * 0.5);
    let denom = 2.0 * k * (1.0 - x_c) + dt;
    let c0 = (dt - 2.0 * k * x_c) / denom;
    let c1 = (dt + 2.0 * k * x_c) / denom;
    let c2 = (2.0 * k * (1.0 - x_c) - dt) / denom;
    let q_raw = (c0 * cur_inflow + c1 * prev_inflow + c2 * prev_outflow).max(0.0);
    let max_out_q = (storage_m3.max(0.0) + cur_inflow.max(0.0) * dt) / dt;
    let q_out = q_raw.min(max_out_q).max(0.0);
    let v_out = q_out * dt;
    let s1 = (storage_m3.max(0.0) + cur_inflow.max(0.0) * dt - v_out).max(0.0);
    (q_out, s1, v_out)
}

/// Persistent physical state for one incremental catchment unit.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CatchmentState {
    pub interception_m: f64,
    pub surface_storage_m: f64,
    pub soil_water_m: f64,
    pub cumulative_infiltration_m: f64,
    pub groundwater_storage_m: f64,
    pub tributary_storage_m3: f64,
    pub last_update_s: f64,
}

impl Default for CatchmentState {
    fn default() -> Self {
        Self {
            interception_m: 0.0,
            surface_storage_m: 0.0,
            soil_water_m: 0.05,
            cumulative_infiltration_m: 0.0,
            groundwater_storage_m: 0.05,
            tributary_storage_m3: 0.0,
            last_update_s: 0.0,
        }
    }
}

impl CatchmentState {
    pub fn total_storage_m3(&self, area_m2: f64) -> f64 {
        (self.interception_m
            + self.surface_storage_m
            + self.soil_water_m
            + self.groundwater_storage_m)
            * area_m2
            + self.tributary_storage_m3
    }

    pub fn to_json_bytes(&self) -> Result<Vec<u8>, serde_json::Error> {
        serde_json::to_vec(self)
    }

    pub fn from_json_bytes(raw: &[u8]) -> Result<Self, serde_json::Error> {
        serde_json::from_slice(raw)
    }
}

/// Physical parameters governing one continuous catchment model.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CatchmentParams {
    pub area_m2: f64,
    pub impervious_fraction: f64,
    pub interception_capacity_m: f64,
    pub surface_depression_m: f64,
    /// Green-Ampt saturated hydraulic conductivity (`m/s`).
    pub ks_m_per_s: f64,
    /// Green-Ampt wetting-front suction head (`m`).
    pub psi_m: f64,
    /// Green-Ampt initial moisture deficit (`m³/m³`).
    pub delta_theta: f64,
    pub root_zone_capacity_m: f64,
    pub field_capacity_m: f64,
    /// Drainage/percolation residence time (`s`).
    pub recharge_k_s: f64,
    /// Groundwater baseflow linear-reservoir constant (`s`).
    pub baseflow_k_s: f64,
    /// Reduced-order tributary linear-reservoir constant (`s`).
    pub tributary_k_s: f64,
}

impl Default for CatchmentParams {
    fn default() -> Self {
        Self {
            area_m2: 1_000_000.0,
            impervious_fraction: 0.2,
            interception_capacity_m: 0.002,
            surface_depression_m: 0.003,
            ks_m_per_s: 5.0e-6,
            psi_m: 0.11,
            delta_theta: 0.25,
            root_zone_capacity_m: 0.25,
            field_capacity_m: 0.15,
            recharge_k_s: 21_600.0,
            baseflow_k_s: 86_400.0,
            tributary_k_s: 3_600.0,
        }
    }
}

/// Single-step output and control-volume balance record from [`CatchmentHydrologyModel::step`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CatchmentStepOutput {
    pub rain_volume_m3: f64,
    pub et_volume_m3: f64,
    pub infiltration_volume_m3: f64,
    pub recharge_volume_m3: f64,
    pub baseflow_volume_m3: f64,
    pub surface_runoff_volume_m3: f64,
    pub outflow_volume_m3: f64,
    pub outflow_discharge_m3_per_s: f64,
    pub delta_storage_m3: f64,
    pub balance_residual_m3: f64,
}

/// Continuous single-catchment hydrological model enforcing exact control-volume closure.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CatchmentHydrologyModel {
    pub params: CatchmentParams,
    pub state: CatchmentState,
    pub destination: RunoffDestination,
}

impl CatchmentHydrologyModel {
    pub fn new(params: CatchmentParams, state: CatchmentState, destination: RunoffDestination) -> Self {
        Self {
            params,
            state,
            destination,
        }
    }

    /// Advances the catchment by `dt_s` under `rain_m_per_s` and potential `pet_m_per_s`.
    pub fn step(&mut self, rain_m_per_s: f64, pet_m_per_s: f64, dt_s: f64) -> CatchmentStepOutput {
        let p = &self.params;
        let area = p.area_m2.max(0.0);
        let dt = dt_s.max(0.0);
        let rain_rate = rain_m_per_s.max(0.0);
        let pet_rate = pet_m_per_s.max(0.0);

        let s_initial = self.state.total_storage_m3(area);
        let rain_m = rain_rate * dt;
        let pet_m = pet_rate * dt;

        // 1. Canopy interception storage.
        let int_cap = p.interception_capacity_m.max(0.0);
        let int_in = rain_m;
        let int_avail = self.state.interception_m + int_in;
        let int_evap = int_avail.min(pet_m);
        let int_after_evap = (int_avail - int_evap).max(0.0);
        let throughfall_m = (int_after_evap - int_cap).max(0.0);
        self.state.interception_m = int_after_evap - throughfall_m;

        let rem_pet_m = (pet_m - int_evap).max(0.0);

        // 2. Pervious / impervious split and surface depression storage.
        let imp = p.impervious_fraction.clamp(0.0, 1.0);
        let perv = 1.0 - imp;
        let surf_avail_m = self.state.surface_storage_m + throughfall_m;
        let surf_cap_m = p.surface_depression_m.max(0.0);

        // Green-Ampt infiltration rate with safe handling of F -> 0 singularity.
        let f_cum = self.state.cumulative_infiltration_m.max(0.0);
        let psi_dtheta = (p.psi_m * p.delta_theta).max(0.0);
        let ga_rate_m_per_s = if f_cum > 1e-6 {
            p.ks_m_per_s.max(0.0) * (1.0 + psi_dtheta / f_cum)
        } else {
            // Very dry initial surface: allow ponded capacity up to available water.
            f64::INFINITY
        };
        let perv_avail_m = surf_avail_m * perv;
        let infil_cap_m = if ga_rate_m_per_s.is_finite() {
            ga_rate_m_per_s * dt * perv
        } else {
            perv_avail_m
        };
        let soil_room_m = (p.root_zone_capacity_m - self.state.soil_water_m).max(0.0);
        let infil_m = perv_avail_m.min(infil_cap_m).min(soil_room_m).max(0.0);
        self.state.cumulative_infiltration_m += infil_m;

        let rem_surf_m = (surf_avail_m - infil_m).max(0.0);
        let surface_runoff_m = (rem_surf_m - surf_cap_m).max(0.0);
        self.state.surface_storage_m = rem_surf_m - surface_runoff_m;

        // 3. Root-zone soil water balance (ET + recharge above field capacity).
        self.state.soil_water_m += infil_m;
        let soil_et_m = self.state.soil_water_m.min(rem_pet_m);
        self.state.soil_water_m = (self.state.soil_water_m - soil_et_m).max(0.0);

        let drainable_m = (self.state.soil_water_m - p.field_capacity_m).max(0.0);
        let (_, recharge_m) = step_linear_reservoir(drainable_m, 0.0, p.recharge_k_s, dt);
        let recharge_m = recharge_m.min(drainable_m);
        self.state.soil_water_m = (self.state.soil_water_m - recharge_m).max(0.0);

        // 4. Groundwater linear reservoir -> baseflow.
        let (gw_next, baseflow_m) =
            step_linear_reservoir(self.state.groundwater_storage_m, recharge_m / dt.max(1e-9), p.baseflow_k_s, dt);
        self.state.groundwater_storage_m = gw_next;

        // 5. Reduced-order tributary linear reservoir routing.
        let inflow_vol_m3 = (surface_runoff_m + baseflow_m) * area;
        let inflow_rate = if dt > 0.0 { inflow_vol_m3 / dt } else { 0.0 };
        let (trib_next, out_vol_m3) =
            step_linear_reservoir(self.state.tributary_storage_m3, inflow_rate, p.tributary_k_s, dt);
        self.state.tributary_storage_m3 = trib_next;
        self.state.last_update_s += dt;

        let rain_vol_m3 = rain_m * area;
        let et_vol_m3 = (int_evap + soil_et_m) * area;
        let s_final = self.state.total_storage_m3(area);
        let delta_s = s_final - s_initial;
        let residual = delta_s - (rain_vol_m3 - et_vol_m3 - out_vol_m3);

        CatchmentStepOutput {
            rain_volume_m3: rain_vol_m3,
            et_volume_m3: et_vol_m3,
            infiltration_volume_m3: infil_m * area,
            recharge_volume_m3: recharge_m * area,
            baseflow_volume_m3: baseflow_m * area,
            surface_runoff_volume_m3: surface_runoff_m * area,
            outflow_volume_m3: out_vol_m3,
            outflow_discharge_m3_per_s: if dt > 0.0 { out_vol_m3 / dt } else { 0.0 },
            delta_storage_m3: delta_s,
            balance_residual_m3: residual,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nash_cascade_and_muskingum_cunge_conserve_mass() {
        let mut storages = vec![0.0_f64; 3];
        let mut total_in = 0.0_f64;
        let mut total_out = 0.0_f64;
        let dt = 300.0;
        for step in 0..40 {
            let q_in = if step < 4 { 10.0 } else { 0.0 };
            total_in += q_in * dt;
            total_out += step_nash_cascade(&mut storages, q_in, 900.0, dt);
        }
        let rem: f64 = storages.iter().sum();
        assert!((total_in - total_out - rem).abs() < 1e-8);

        let mut s = 0.0;
        let mut prev_q_in = 0.0;
        let mut prev_q_out = 0.0;
        let mut mc_in = 0.0;
        let mut mc_out = 0.0;
        for step in 0..40 {
            let q_in = if step < 5 { 8.0 } else { 0.0 };
            let (q_out, s_next, v_out) =
                step_muskingum_cunge(prev_q_in, q_in, prev_q_out, s, 1200.0, 0.2, dt);
            mc_in += q_in * dt;
            mc_out += v_out;
            s = s_next;
            prev_q_in = q_in;
            prev_q_out = q_out;
        }
        assert!((mc_in - mc_out - s).abs() < 1e-8);
    }

    #[test]
    fn dry_vs_saturated_zero_extreme_repeated_and_checkpoint_restart_close_balance() {
        let params = CatchmentParams::default();
        let dt = 3_600.0;

        // Dry vs saturated antecedent soil moisture.
        let mut dry = CatchmentHydrologyModel::new(
            params.clone(),
            CatchmentState {
                soil_water_m: 0.02,
                cumulative_infiltration_m: 0.0,
                ..CatchmentState::default()
            },
            RunoffDestination::DirectCoastalDrainage,
        );
        let mut sat = CatchmentHydrologyModel::new(
            params.clone(),
            CatchmentState {
                soil_water_m: params.root_zone_capacity_m,
                cumulative_infiltration_m: 0.1,
                ..CatchmentState::default()
            },
            RunoffDestination::DirectCoastalDrainage,
        );
        let r_dry = dry.step(0.02 / dt, 0.0, dt);
        let r_sat = sat.step(0.02 / dt, 0.0, dt);
        assert!(r_sat.surface_runoff_volume_m3 > r_dry.surface_runoff_volume_m3);
        assert!(r_dry.balance_residual_m3.abs() / r_dry.rain_volume_m3.max(1.0) < 1e-10);
        assert!(r_sat.balance_residual_m3.abs() / r_sat.rain_volume_m3.max(1.0) < 1e-10);

        // Zero rain, extreme rain, long-duration repeated storms + checkpoint restart equivalence.
        let mut full = CatchmentHydrologyModel::new(
            params.clone(),
            CatchmentState::default(),
            RunoffDestination::ReducedTributary {
                tributary: "trib_a".to_owned(),
            },
        );
        let mut split = full.clone();
        let mut total_rain = 1.0_f64;
        for h in 0..72 {
            let rain_m = if h < 2 {
                0.0
            } else if h == 10 {
                0.15 // extreme cloudburst
            } else if (20..26).contains(&h) || (48..54).contains(&h) {
                0.025 // repeated storms
            } else {
                0.0
            };
            let out_f = full.step(rain_m / dt, 1e-7, dt);
            total_rain += out_f.rain_volume_m3;
            assert!(out_f.balance_residual_m3.abs() / total_rain < 1e-10);

            if h == 30 {
                let ckpt = split.state.to_json_bytes().expect("serialize ckpt");
                split.state = CatchmentState::from_json_bytes(&ckpt).expect("restore ckpt");
            }
            let out_s = split.step(rain_m / dt, 1e-7, dt);
            assert!((out_f.outflow_volume_m3 - out_s.outflow_volume_m3).abs() < 1e-10);
        }
        assert!((full.state.last_update_s - 72.0 * dt).abs() < 1e-9);
    }
}
