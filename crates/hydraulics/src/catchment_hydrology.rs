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
    #[serde(default)]
    pub pervious_surface_storage_m: f64,
    #[serde(default)]
    pub impervious_surface_storage_m: f64,
    pub soil_water_m: f64,
    /// Cumulative infiltration depth over the pervious fraction (`m`).
    pub cumulative_infiltration_m: f64,
    pub groundwater_storage_m: f64,
    pub tributary_storage_m3: f64,
    pub last_update_s: f64,
}

impl Default for CatchmentState {
    fn default() -> Self {
        Self {
            interception_m: 0.0,
            pervious_surface_storage_m: 0.0,
            impervious_surface_storage_m: 0.0,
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
            + self.pervious_surface_storage_m
            + self.impervious_surface_storage_m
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

/// Solves the integrated ponded Green-Ampt equation for `F_2 >= f1`:
/// `dt_s = (1 / ks) * ((F_2 - f1) - a * ln((F_2 + a) / (f1 + a)))`
/// where `a = psi_f * delta_theta > 0` and `ks > 0`.
///
/// Uses safeguarded Newton-Raphson with strict bracketing.
fn solve_green_ampt_ponded(f1: f64, ks: f64, a: f64, dt_s: f64) -> f64 {
    if dt_s <= 0.0 || ks <= 0.0 {
        return f1;
    }
    if a <= 0.0 {
        return f1 + ks * dt_s;
    }
    let f1 = f1.max(0.0);
    let residual = |f2: f64| -> f64 {
        ((f2 - f1) - a * ((f2 + a) / (f1 + a)).ln()) / ks - dt_s
    };
    let deriv = |f2: f64| -> f64 { (f2 / (f2 + a)) / ks };

    let mut lo = f1;
    // Upper bound guaranteed >= exact root since infiltration rate > ks for finite F.
    let mut hi = f1 + ks * dt_s + (2.0 * ks * a * dt_s).sqrt() + a.min(ks * dt_s);
    while residual(hi) < 0.0 {
        hi = f1 + (hi - f1) * 2.0;
    }

    // Initial guess inside bracket.
    let mut x = (f1 + ks * dt_s + 0.5 * (2.0 * ks * a * dt_s).sqrt()).clamp(lo, hi);
    for _ in 0..80 {
        let fx = residual(x);
        if fx.abs() <= 1e-12 * dt_s.max(1.0) || (hi - lo) <= 1e-14 * x.max(1.0) {
            break;
        }
        if fx < 0.0 {
            lo = x;
        } else {
            hi = x;
        }
        let dfx = deriv(x);
        let newton = if dfx > 1e-18 { x - fx / dfx } else { f64::NAN };
        if newton.is_finite() && newton > lo && newton < hi {
            x = newton;
        } else {
            x = 0.5 * (lo + hi);
        }
    }
    x.max(f1)
}

/// Computes ponding-aware Green-Ampt potential infiltration depth (`m`, pervious-area basis)
/// over interval `dt_s` given initial cumulative infiltration `f1` and constant supply rate
/// `supply_rate_m_per_s`.
pub fn green_ampt_infiltration_step(
    f1: f64,
    supply_rate_m_per_s: f64,
    ks_m_per_s: f64,
    psi_m: f64,
    delta_theta: f64,
    dt_s: f64,
) -> f64 {
    let dt = dt_s.max(0.0);
    let i = supply_rate_m_per_s.max(0.0);
    let ks = ks_m_per_s.max(0.0);
    let f1 = f1.max(0.0);
    let supply_depth = i * dt;
    if dt == 0.0 || i == 0.0 || ks == 0.0 {
        return 0.0;
    }
    let a = (psi_m * delta_theta).max(0.0);
    if a == 0.0 {
        return supply_depth.min(ks * dt);
    }

    // Already ponded at step start.
    if f1 > 0.0 && i >= ks * (1.0 + a / f1) {
        let f2 = solve_green_ampt_ponded(f1, ks, a, dt);
        return (f2 - f1).clamp(0.0, supply_depth);
    }

    // Supply rate cannot exceed saturated hydraulic conductivity -> never ponds.
    if i <= ks {
        return supply_depth;
    }

    // Unponded at start with i > ks: compute exact ponding depth F_p.
    let fp = ks * a / (i - ks);
    if f1 + supply_depth <= fp {
        // Rainfall-limited for the entire interval.
        return supply_depth;
    }

    // Ponding starts at exact time t_p within the interval.
    let tp = ((fp - f1).max(0.0) / i).clamp(0.0, dt);
    let f_start = f1.max(fp);
    let dt_ponded = (dt - tp).max(0.0);
    let f2 = solve_green_ampt_ponded(f_start, ks, a, dt_ponded);
    (f2 - f1).clamp(0.0, supply_depth)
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

        // 2. Fixed pervious / impervious split with separate surface depression pools.
        let imp = p.impervious_fraction.clamp(0.0, 1.0);
        let perv = 1.0 - imp;
        let surf_cap_total = p.surface_depression_m.max(0.0);

        // Impervious pool: never infiltrates.
        let imp_avail_m = self.state.impervious_surface_storage_m + throughfall_m * imp;
        let imp_cap_m = surf_cap_total * imp;
        let imp_runoff_m = (imp_avail_m - imp_cap_m).max(0.0);
        self.state.impervious_surface_storage_m = (imp_avail_m - imp_runoff_m).max(0.0);

        // Pervious pool: ponding-aware integrated Green-Ampt infiltration.
        let perv_avail_m = self.state.pervious_surface_storage_m + throughfall_m * perv;
        let perv_cap_m = surf_cap_total * perv;
        let soil_room_m = (p.root_zone_capacity_m - self.state.soil_water_m).max(0.0);
        let (infil_m, delta_f_local) = if perv > 0.0 && dt > 0.0 && perv_avail_m > 0.0 {
            let perv_avail_local_m = perv_avail_m / perv;
            let supply_rate = perv_avail_local_m / dt;
            let soil_room_local_m = soil_room_m / perv;
            let pot_df_local = green_ampt_infiltration_step(
                self.state.cumulative_infiltration_m,
                supply_rate,
                p.ks_m_per_s,
                p.psi_m,
                p.delta_theta,
                dt,
            );
            let df_local = pot_df_local
                .min(perv_avail_local_m)
                .min(soil_room_local_m)
                .max(0.0);
            (df_local * perv, df_local)
        } else {
            (0.0, 0.0)
        };
        if delta_f_local > 0.0 {
            self.state.cumulative_infiltration_m += delta_f_local;
        } else if dt > 0.0 && self.state.cumulative_infiltration_m > 0.0 {
            // Inter-event wetting-front recovery coordinated with root-zone moisture deficit.
            let sat_frac = (self.state.soil_water_m / p.root_zone_capacity_m.max(1e-9)).clamp(0.0, 1.0);
            let dry_factor = (1.0 - sat_frac).max(0.1);
            let recovery_k_s = p.recharge_k_s.max(3_600.0);
            self.state.cumulative_infiltration_m *= (-dry_factor * dt / recovery_k_s).exp();
        }

        let rem_perv_m = (perv_avail_m - infil_m).max(0.0);
        let perv_runoff_m = (rem_perv_m - perv_cap_m).max(0.0);
        self.state.pervious_surface_storage_m = (rem_perv_m - perv_runoff_m).max(0.0);

        let surface_runoff_m = imp_runoff_m + perv_runoff_m;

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

    #[test]
    fn integrated_green_ampt_matches_analytical_ponding_time_and_recovers_between_events() {
        let ks = 5.0e-6;
        let psi = 0.11;
        let dtheta = 0.25;
        let a = psi * dtheta;
        let supply_rate = 2.0e-5; // 72 mm/hr (> ks)
        let fp = ks * a / (supply_rate - ks);
        let tp = fp / supply_rate;
        let dt = 3_600.0;
        assert!(tp > 0.0 && tp < dt);

        // Before ponding, infiltration equals exact rainfall supply.
        let pre = green_ampt_infiltration_step(0.0, supply_rate, ks, psi, dtheta, tp * 0.5);
        assert!((pre - supply_rate * tp * 0.5).abs() < 1e-12);

        // Across ponding, verify residual of integrated Green-Ampt equation is near zero.
        let f_total = green_ampt_infiltration_step(0.0, supply_rate, ks, psi, dtheta, dt);
        assert!(f_total > fp && f_total < supply_rate * dt);
        let elapsed_ponded = ((f_total - fp) - a * ((f_total + a) / (fp + a)).ln()) / ks;
        assert!((elapsed_ponded - (dt - tp)).abs() < 1e-9);

        // Inter-event cumulative infiltration recovery reduces F during dry hours without breaking balance.
        let params = CatchmentParams::default();
        let mut model = CatchmentHydrologyModel::new(
            params.clone(),
            CatchmentState {
                soil_water_m: 0.08,
                cumulative_infiltration_m: 0.05,
                ..CatchmentState::default()
            },
            RunoffDestination::DirectCoastalDrainage,
        );
        let f_before = model.state.cumulative_infiltration_m;
        for _ in 0..24 {
            let out = model.step(0.0, 5e-8, 3_600.0);
            assert!(out.balance_residual_m3.abs() < 1e-9);
        }
        assert!(model.state.cumulative_infiltration_m < f_before);
    }

    #[test]
    fn separate_surface_stores_and_timestep_convergence() {
        let params = CatchmentParams {
            impervious_fraction: 0.4,
            surface_depression_m: 0.002,
            ..CatchmentParams::default()
        };
        let duration_s = 12.0 * 3_600.0;
        let rain_fn = |t_s: f64| -> f64 {
            if (3_600.0..10_800.0).contains(&t_s) {
                2.5e-5 // 90 mm/hr 2-hour storm
            } else {
                0.0
            }
        };

        let run_dt = |dt_s: f64| -> (f64, f64, f64, f64, f64) {
            let n = (duration_s / dt_s).round() as usize;
            let mut m = CatchmentHydrologyModel::new(
                params.clone(),
                CatchmentState::default(),
                RunoffDestination::DirectCoastalDrainage,
            );
            let mut total_rain = 0.0;
            let mut total_out = 0.0;
            let mut total_infil = 0.0;
            let mut total_baseflow = 0.0;
            let mut peak_q = 0.0_f64;
            let mut peak_t = 0.0_f64;
            for step in 0..n {
                let t = step as f64 * dt_s;
                let out = m.step(rain_fn(t), 0.0, dt_s);
                total_rain += out.rain_volume_m3;
                total_out += out.outflow_volume_m3;
                total_infil += out.infiltration_volume_m3;
                total_baseflow += out.baseflow_volume_m3;
                if out.outflow_discharge_m3_per_s > peak_q {
                    peak_q = out.outflow_discharge_m3_per_s;
                    peak_t = t + dt_s;
                }
                assert!(
                    out.balance_residual_m3.abs() / total_rain.max(1.0) < 1e-10,
                    "mass balance error at dt={dt_s}, step={step}: {}",
                    out.balance_residual_m3
                );
            }
            // Impervious depression pool retains water even while pervious pool infiltrates.
            assert!(m.state.impervious_surface_storage_m > 0.0);
            (total_out, peak_q, total_infil, total_baseflow, peak_t)
        };

        let fine = run_dt(60.0);
        let med_300 = run_dt(300.0);
        let med_900 = run_dt(900.0);
        let med_1800 = run_dt(1800.0);
        let coarse = run_dt(3600.0);

        // Coarse vs fine must agree within reasonable numerical bounds, and 300 s closely matches 60 s.
        let rel = |a: f64, b: f64| (a - b).abs() / b.max(1e-9);
        assert!(rel(med_300.0, fine.0) < 0.03, "vol 300 vs 60: {} vs {}", med_300.0, fine.0);
        assert!(rel(med_300.1, fine.1) < 0.05, "peak 300 vs 60: {} vs {}", med_300.1, fine.1);
        assert!(rel(med_300.2, fine.2) < 0.03, "infil 300 vs 60: {} vs {}", med_300.2, fine.2);
        assert!(rel(med_300.3, fine.3) < 0.03, "bf 300 vs 60: {} vs {}", med_300.3, fine.3);
        assert!(rel(med_900.0, fine.0) < 0.08, "vol 900 vs 60");
        assert!(rel(med_1800.0, fine.0) < 0.15, "vol 1800 vs 60");
        assert!(rel(coarse.0, fine.0) < 0.25, "vol 3600 vs 60");
        assert!((med_300.4 - fine.4).abs() <= 600.0, "peak timing 300 vs 60");
    }
}
