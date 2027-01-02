//! Canonical forecast execution pipeline combining continuous catchment hydrology,
//! reduced-order tributary routing, destination-scoped lateral coupling, and multi-branch
//! 1D/2D river-network simulation.

use serde::{Deserialize, Serialize};

use crate::catchment_hydrology::{
    CatchmentHydrologyModel, CatchmentParams, CatchmentState, CatchmentStepOutput,
    RunoffDestination, step_linear_reservoir, step_muskingum_cunge, step_nash_cascade,
};
use crate::river_network::{
    ReachSolverOperator, RiverNetworkCheckpoint, RiverNetworkReport, RiverNetworkSpec,
    run_river_network,
};
use arus_model_api::{ModelError, Result};

/// Optional reduced-order routing law applied after a catchment unit discharges into a tributary.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TributaryRoutingSpec {
    LinearReservoir { k_s: f64 },
    NashCascade { n_reservoirs: usize, k_s: f64 },
    MuskingumCunge { k_s: f64, x: f64 },
}

/// Configuration for one incremental catchment unit participating in a canonical forecast run.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CatchmentUnitConfig {
    pub id: String,
    pub params: CatchmentParams,
    pub destination: RunoffDestination,
    #[serde(default)]
    pub tributary_routing: Option<TributaryRoutingSpec>,
    /// Optional target hydraulic cell `(branch, cell)` receiving routed outflow from a
    /// `ReducedTributary` unit.
    #[serde(default)]
    pub receiving_hydraulic_cell: Option<(usize, usize)>,
}

/// Persistent state checkpoint for one catchment unit and its optional tributary router.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CatchmentUnitCheckpoint {
    pub id: String,
    pub state: CatchmentState,
    #[serde(default)]
    pub nash_storages_m3: Vec<f64>,
    #[serde(default)]
    pub mc_prev_inflow_m3_per_s: f64,
    #[serde(default)]
    pub mc_prev_outflow_m3_per_s: f64,
    #[serde(default)]
    pub mc_storage_m3: f64,
}

/// Combined hydrology and river-network checkpoint enabling exact restart equivalence.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ForecastCheckpoint {
    pub catchment_units: Vec<CatchmentUnitCheckpoint>,
    #[serde(default)]
    pub network_checkpoint: Option<RiverNetworkCheckpoint>,
    #[serde(default)]
    pub basin_id: Option<String>,
    #[serde(default)]
    pub state_timestamp_utc: Option<i64>,
    #[serde(default)]
    pub input_cutoff_utc: Option<i64>,
    #[serde(default)]
    pub geometry_revision: Option<String>,
    #[serde(default)]
    pub parameter_revision: Option<String>,
    #[serde(default)]
    pub content_sha256: Option<String>,
}

fn write_canonical_json(val: &serde_json::Value, out: &mut Vec<u8>) {
    match val {
        serde_json::Value::Null => out.extend_from_slice(b"null"),
        serde_json::Value::Bool(b) => out.extend_from_slice(if *b { b"true" } else { b"false" }),
        serde_json::Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                out.extend_from_slice(i.to_string().as_bytes());
            } else if let Some(u) = n.as_u64() {
                out.extend_from_slice(u.to_string().as_bytes());
            } else if let Some(f) = n.as_f64() {
                let norm = if f == 0.0 { 0.0 } else { f };
                out.extend_from_slice(format!("{norm:.12e}").as_bytes());
            } else {
                out.extend_from_slice(n.to_string().as_bytes());
            }
        }
        serde_json::Value::String(s) => {
            out.extend_from_slice(serde_json::to_string(s).unwrap_or_default().as_bytes());
        }
        serde_json::Value::Array(arr) => {
            out.push(b'[');
            for (i, item) in arr.iter().enumerate() {
                if i > 0 {
                    out.push(b',');
                }
                write_canonical_json(item, out);
            }
            out.push(b']');
        }
        serde_json::Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            out.push(b'{');
            for (i, k) in keys.iter().enumerate() {
                if i > 0 {
                    out.push(b',');
                }
                out.extend_from_slice(serde_json::to_string(k).unwrap_or_default().as_bytes());
                out.push(b':');
                write_canonical_json(&map[*k], out);
            }
            out.push(b'}');
        }
    }
}

/// Computes the canonical lowercase hex SHA-256 over a [`ForecastCheckpoint`] with
/// `content_sha256` cleared to `None`, normalized for exact JSON round-trip stability
/// across Rust, Python, and JavaScript serializers.
pub fn compute_checkpoint_sha256(ckpt: &ForecastCheckpoint) -> String {
    use sha2::{Digest, Sha256};
    let mut canonical = ckpt.clone();
    canonical.content_sha256 = None;
    let val = serde_json::to_value(&canonical).unwrap_or(serde_json::Value::Null);
    let mut bytes = Vec::new();
    write_canonical_json(&val, &mut bytes);
    let digest = Sha256::digest(&bytes);
    let mut hex = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write;
        let _ = write!(&mut hex, "{b:02x}");
    }
    hex
}

/// Parses an integer unix-seconds string or `YYYY-MM-DDTHH:MM:SSZ` UTC timestamp into epoch seconds.
fn parse_utc_epoch_s(raw: &str) -> Option<i64> {
    let s = raw.trim();
    if let Ok(v) = s.parse::<i64>() {
        return Some(v);
    }
    let s = s.strip_suffix('Z').or_else(|| s.strip_suffix("+00:00"))?;
    let (date, time) = s.split_once('T')?;
    let mut dp = date.split('-');
    let y: i64 = dp.next()?.parse().ok()?;
    let m: u32 = dp.next()?.parse().ok()?;
    let d: u32 = dp.next()?.parse().ok()?;
    let mut tp = time.split(':');
    let hh: i64 = tp.next()?.parse().ok()?;
    let mm: i64 = tp.next()?.parse().ok()?;
    let ss_raw = tp.next()?;
    let ss: i64 = ss_raw.split('.').next()?.parse().ok()?;
    // Howard Hinnant civil-from-days inverse.
    let y_adj = y - if m <= 2 { 1 } else { 0 };
    let era = if y_adj >= 0 { y_adj } else { y_adj - 399 } / 400;
    let yoe = (y_adj - era * 400) as u64;
    let mp = if m > 2 { m - 3 } else { m + 9 } as u64;
    let doy = (153 * mp + 2) / 5 + (d as u64) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + (doe as i64) - 719_468;
    Some(days * 86_400 + hh * 3_600 + mm * 60 + ss)
}

/// Canonical specification for a single executable forecast or replay run.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ForecastRunSpec {
    pub issue_time_utc: String,
    pub observation_cutoff_utc: String,
    pub horizon_s: f64,
    pub dt_s: f64,
    pub atlas_release: String,
    pub forcing_revision: String,
    pub parameter_revision: String,
    #[serde(default)]
    pub basin_id: Option<String>,
    #[serde(default)]
    pub geometry_revision: Option<String>,
    #[serde(default)]
    pub strict_causal_checkpoint: bool,
    #[serde(default)]
    pub initial_checkpoint: Option<ForecastCheckpoint>,
    pub catchment_configs: Vec<CatchmentUnitConfig>,
    /// Rain rate forcing matrix shaped `[n_steps][n_units]` in `m/s`.
    pub forcing_rain_m_per_s: Vec<Vec<f64>>,
    /// Potential evapotranspiration forcing matrix shaped `[n_steps][n_units]` in `m/s`.
    pub forcing_pet_m_per_s: Vec<Vec<f64>>,
    #[serde(default)]
    pub reach_operator: Option<ReachSolverOperator>,
    pub hydraulic_spec: RiverNetworkSpec,
}

/// Output report emitted by [`run_forecast_spec`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ForecastRunReport {
    pub issue_time_utc: String,
    pub observation_cutoff_utc: String,
    pub horizon_s: f64,
    pub atlas_release: String,
    pub forcing_revision: String,
    pub parameter_revision: String,
    pub total_rain_m3: f64,
    pub total_et_m3: f64,
    pub total_infiltration_m3: f64,
    pub total_routed_m3: f64,
    pub total_accepted_hydraulic_inflow_m3: f64,
    pub total_external_and_coastal_m3: f64,
    pub total_direct_hydraulic_inflow_m3: f64,
    pub total_reduced_tributary_outflow_m3: f64,
    pub total_urban_drainage_m3: f64,
    pub total_coastal_drainage_m3: f64,
    pub total_external_domain_m3: f64,
    pub total_unresolved_m3: f64,
    pub allocation_residual_m3: f64,
    pub catchment_balance_residual_m3: f64,
    pub hydrology_checkpoint: ForecastCheckpoint,
    pub network_report: RiverNetworkReport,
}

/// Single-catchment differential reference input used by `--run-hydrology-ref`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HydrologyRefInput {
    pub params: CatchmentParams,
    pub initial_state: CatchmentState,
    pub dt_s: f64,
    pub rain_m_per_s: Vec<f64>,
    pub pet_m_per_s: Vec<f64>,
}

/// Single-catchment differential reference output emitted by `--run-hydrology-ref`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HydrologyRefOutput {
    pub steps: Vec<CatchmentStepOutput>,
    pub final_state: CatchmentState,
}

/// Optional continuous catchment hydrology input driving a coastal routing reach.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CoastalHydrologyInput {
    pub params: CatchmentParams,
    pub initial_state: CatchmentState,
    pub rain_m_per_s: Vec<f64>,
    pub pet_m_per_s: Vec<f64>,
}

/// Single reach entry in a conservative reduced-order coastal routing DAG.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CoastalReachRoutingSpec {
    pub reach_id: String,
    #[serde(default)]
    pub downstream_reach_id: Option<String>,
    pub k_reservoir_s: f64,
    pub area_m2: f64,
    #[serde(default)]
    pub initial_storage_m3: f64,
    #[serde(default)]
    pub inflow_m3_per_s: Vec<f64>,
    #[serde(default)]
    pub hydrology: Option<CoastalHydrologyInput>,
}

/// Specification for executing a conservative linear-reservoir coastal river DAG.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CoastalRoutingSpec {
    pub dt_s: f64,
    pub reaches: Vec<CoastalReachRoutingSpec>,
}

/// Mass-closed aggregate report emitted by [`run_coastal_routing`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CoastalRoutingReport {
    pub executed_reach_count: usize,
    pub executed_area_m2: f64,
    #[serde(default)]
    pub hydrology_executed_reach_count: usize,
    #[serde(default)]
    pub hydrology_executed_area_m2: f64,
    #[serde(default)]
    pub total_gross_rain_m3: f64,
    #[serde(default)]
    pub total_et_m3: f64,
    #[serde(default)]
    pub total_infiltration_m3: f64,
    #[serde(default)]
    pub total_soil_and_gw_storage_change_m3: f64,
    #[serde(default)]
    pub total_effective_runoff_m3: f64,
    pub total_generated_runoff_m3: f64,
    pub total_accepted_inflow_m3: f64,
    pub total_terminal_discharge_m3: f64,
    pub total_storage_change_m3: f64,
    pub total_unresolved_m3: f64,
    pub mass_balance_residual_m3: f64,
    pub mass_balance_rel_err: f64,
    pub per_reach_terminal_outflow_m3: std::collections::BTreeMap<String, f64>,
}

/// Executes exact discrete linear-reservoir routing in topological DAG order,
/// optionally running full continuous catchment hydrology per reach.
pub fn run_coastal_routing(spec: &CoastalRoutingSpec) -> Result<CoastalRoutingReport> {
    use std::collections::{BTreeMap, HashMap, VecDeque};

    if !spec.dt_s.is_finite() || spec.dt_s <= 0.0 {
        return Err(ModelError::InvalidInput(
            "coastal routing dt_s must be finite and positive".to_owned(),
        ));
    }
    let n = spec.reaches.len();
    if n == 0 {
        return Ok(CoastalRoutingReport {
            executed_reach_count: 0,
            executed_area_m2: 0.0,
            hydrology_executed_reach_count: 0,
            hydrology_executed_area_m2: 0.0,
            total_gross_rain_m3: 0.0,
            total_et_m3: 0.0,
            total_infiltration_m3: 0.0,
            total_soil_and_gw_storage_change_m3: 0.0,
            total_effective_runoff_m3: 0.0,
            total_generated_runoff_m3: 0.0,
            total_accepted_inflow_m3: 0.0,
            total_terminal_discharge_m3: 0.0,
            total_storage_change_m3: 0.0,
            total_unresolved_m3: 0.0,
            mass_balance_residual_m3: 0.0,
            mass_balance_rel_err: 0.0,
            per_reach_terminal_outflow_m3: BTreeMap::new(),
        });
    }

    let n_steps = spec.reaches[0]
        .hydrology
        .as_ref()
        .map(|h| h.rain_m_per_s.len())
        .unwrap_or(spec.reaches[0].inflow_m3_per_s.len());
    let mut id_to_idx: HashMap<&str, usize> = HashMap::with_capacity(n);
    for (idx, r) in spec.reaches.iter().enumerate() {
        if id_to_idx.insert(r.reach_id.as_str(), idx).is_some() {
            return Err(ModelError::InvalidInput(format!(
                "duplicate coastal reach_id '{}'",
                r.reach_id
            )));
        }
        if let Some(h) = &r.hydrology {
            if h.rain_m_per_s.len() != n_steps || h.pet_m_per_s.len() != n_steps {
                return Err(ModelError::InvalidInput(format!(
                    "coastal reach '{}' hydrology forcing length must equal {n_steps}",
                    r.reach_id
                )));
            }
        } else if r.inflow_m3_per_s.len() != n_steps {
            return Err(ModelError::InvalidInput(format!(
                "coastal reach '{}' inflow length {} != {}",
                r.reach_id,
                r.inflow_m3_per_s.len(),
                n_steps
            )));
        }
    }

    let mut downstream_idx: Vec<Option<usize>> = vec![None; n];
    let mut missing_downstream: Vec<bool> = vec![false; n];
    let mut indegree: Vec<usize> = vec![0; n];
    for (idx, r) in spec.reaches.iter().enumerate() {
        if let Some(dn_id) = r.downstream_reach_id.as_deref() {
            if let Some(&dn) = id_to_idx.get(dn_id) {
                downstream_idx[idx] = Some(dn);
                indegree[dn] += 1;
            } else {
                missing_downstream[idx] = true;
            }
        }
    }

    let mut q: VecDeque<usize> = (0..n).filter(|&i| indegree[i] == 0).collect();
    let mut topo_order: Vec<usize> = Vec::with_capacity(n);
    while let Some(u) = q.pop_front() {
        topo_order.push(u);
        if let Some(dn) = downstream_idx[u] {
            indegree[dn] -= 1;
            if indegree[dn] == 0 {
                q.push_back(dn);
            }
        }
    }
    if topo_order.len() != n {
        return Err(ModelError::InvalidInput(
            "coastal routing DAG contains a cycle".to_owned(),
        ));
    }

    let mut models: Vec<Option<CatchmentHydrologyModel>> = Vec::with_capacity(n);
    let mut hydrology_executed_reach_count = 0usize;
    let mut hydrology_executed_area_m2 = 0.0_f64;
    let mut initial_catchment_storage_total = 0.0_f64;
    for r in &spec.reaches {
        if let Some(h) = &r.hydrology {
            hydrology_executed_reach_count += 1;
            hydrology_executed_area_m2 += r.area_m2.max(0.0);
            initial_catchment_storage_total += h.initial_state.total_storage_m3(h.params.area_m2.max(0.0));
            models.push(Some(CatchmentHydrologyModel::new(
                h.params.clone(),
                h.initial_state.clone(),
                RunoffDestination::DirectCoastalDrainage,
            )));
        } else {
            models.push(None);
        }
    }

    let mut storages: Vec<f64> = spec
        .reaches
        .iter()
        .map(|r| r.initial_storage_m3.max(0.0))
        .collect();
    let initial_storage_total: f64 = storages.iter().sum();
    let executed_area_m2: f64 = spec.reaches.iter().map(|r| r.area_m2.max(0.0)).sum();
    let mut total_gross_rain_m3 = 0.0_f64;
    let mut total_et_m3 = 0.0_f64;
    let mut total_infiltration_m3 = 0.0_f64;
    let mut total_effective_runoff_m3 = 0.0_f64;
    let mut total_direct_inflow_m3 = 0.0_f64;
    let mut total_generated_runoff_m3 = 0.0_f64;
    let mut total_accepted_inflow_m3 = 0.0_f64;
    let mut total_terminal_discharge_m3 = 0.0_f64;
    let mut total_unresolved_m3 = 0.0_f64;
    let mut per_reach_terminal_outflow_m3: BTreeMap<String, f64> = BTreeMap::new();

    for step_idx in 0..n_steps {
        let mut upstream_q = vec![0.0_f64; n];
        for &r_idx in &topo_order {
            let r = &spec.reaches[r_idx];
            let local_q = if let (Some(model), Some(h)) = (&mut models[r_idx], &r.hydrology) {
                let out = model.step(h.rain_m_per_s[step_idx], h.pet_m_per_s[step_idx], spec.dt_s);
                total_gross_rain_m3 += out.rain_volume_m3;
                total_et_m3 += out.et_volume_m3;
                total_infiltration_m3 += out.infiltration_volume_m3;
                total_effective_runoff_m3 += out.outflow_volume_m3;
                out.outflow_discharge_m3_per_s
            } else {
                let raw = r.inflow_m3_per_s[step_idx];
                let q_pos = if raw.is_finite() { raw.max(0.0) } else { 0.0 };
                total_direct_inflow_m3 += q_pos * spec.dt_s;
                q_pos
            };
            let local_vol = local_q * spec.dt_s;
            total_generated_runoff_m3 += local_vol;
            total_accepted_inflow_m3 += local_vol;

            let q_in = local_q + upstream_q[r_idx];
            let (s_next, v_out) =
                step_linear_reservoir(storages[r_idx], q_in, r.k_reservoir_s, spec.dt_s);
            storages[r_idx] = s_next;

            if let Some(dn) = downstream_idx[r_idx] {
                upstream_q[dn] += v_out / spec.dt_s;
            } else if missing_downstream[r_idx] {
                total_unresolved_m3 += v_out;
            } else {
                total_terminal_discharge_m3 += v_out;
                *per_reach_terminal_outflow_m3
                    .entry(r.reach_id.clone())
                    .or_insert(0.0) += v_out;
            }
        }
    }

    let final_catchment_storage_total: f64 = models
        .iter()
        .flatten()
        .map(|m| m.state.total_storage_m3(m.params.area_m2.max(0.0)))
        .sum();
    let total_soil_and_gw_storage_change_m3 =
        final_catchment_storage_total - initial_catchment_storage_total;

    let final_storage_total: f64 = storages.iter().sum();
    let total_storage_change_m3 = final_storage_total - initial_storage_total;
    let (mass_balance_residual_m3, denom) = if hydrology_executed_reach_count > 0 {
        let total_ds = total_soil_and_gw_storage_change_m3 + total_storage_change_m3;
        let total_in = total_gross_rain_m3 + total_direct_inflow_m3;
        let total_out = total_et_m3 + total_terminal_discharge_m3 + total_unresolved_m3;
        (total_ds - (total_in - total_out), total_in.max(1.0))
    } else {
        (
            total_storage_change_m3
                - (total_generated_runoff_m3 - total_terminal_discharge_m3 - total_unresolved_m3),
            total_generated_runoff_m3.max(1.0),
        )
    };
    let mass_balance_rel_err = mass_balance_residual_m3.abs() / denom;

    Ok(CoastalRoutingReport {
        executed_reach_count: n,
        executed_area_m2,
        hydrology_executed_reach_count,
        hydrology_executed_area_m2,
        total_gross_rain_m3,
        total_et_m3,
        total_infiltration_m3,
        total_soil_and_gw_storage_change_m3,
        total_effective_runoff_m3,
        total_generated_runoff_m3,
        total_accepted_inflow_m3,
        total_terminal_discharge_m3,
        total_storage_change_m3,
        total_unresolved_m3,
        mass_balance_residual_m3,
        mass_balance_rel_err,
        per_reach_terminal_outflow_m3,
    })
}

/// Runs a single continuous catchment time series for exact cross-language differential checks.
pub fn run_hydrology_ref(input: &HydrologyRefInput) -> Result<HydrologyRefOutput> {
    if input.rain_m_per_s.len() != input.pet_m_per_s.len() {
        return Err(ModelError::InvalidInput(
            "rain_m_per_s and pet_m_per_s lengths must match".to_owned(),
        ));
    }
    if !input.dt_s.is_finite() || input.dt_s <= 0.0 {
        return Err(ModelError::InvalidInput(
            "dt_s must be finite and positive".to_owned(),
        ));
    }
    let mut model = CatchmentHydrologyModel::new(
        input.params.clone(),
        input.initial_state.clone(),
        RunoffDestination::DirectCoastalDrainage,
    );
    let mut steps = Vec::with_capacity(input.rain_m_per_s.len());
    for (&r, &pet) in input.rain_m_per_s.iter().zip(input.pet_m_per_s.iter()) {
        steps.push(model.step(r, pet, input.dt_s));
    }
    Ok(HydrologyRefOutput {
        steps,
        final_state: model.state,
    })
}

/// Executes the canonical forecast pipeline:
/// continuous catchment hydrology -> reduced-order tributary routing -> destination-scoped
/// lateral inflows -> multi-branch 1D/2D river network -> reports and restart checkpoint.
pub fn run_forecast_spec(spec: &ForecastRunSpec) -> Result<ForecastRunReport> {
    if !spec.dt_s.is_finite() || spec.dt_s <= 0.0 {
        return Err(ModelError::InvalidInput(
            "forecast spec dt_s must be finite and positive".to_owned(),
        ));
    }
    if let Some(ckpt) = &spec.initial_checkpoint {
        let strict = spec.strict_causal_checkpoint
            || ckpt.content_sha256.is_some()
            || ckpt.basin_id.is_some()
            || ckpt.geometry_revision.is_some();
        let issue_epoch = parse_utc_epoch_s(&spec.issue_time_utc);
        if spec.strict_causal_checkpoint {
            if ckpt.state_timestamp_utc.is_none() || ckpt.input_cutoff_utc.is_none() {
                return Err(ModelError::InvalidInput(
                    "strict causal checkpoint requires state_timestamp_utc and input_cutoff_utc"
                        .to_owned(),
                ));
            }
            if issue_epoch.is_none() {
                return Err(ModelError::InvalidInput(format!(
                    "malformed issue_time_utc '{}'",
                    spec.issue_time_utc
                )));
            }
        }
        if let Some(issue_ep) = issue_epoch {
            if let Some(st_ts) = ckpt.state_timestamp_utc
                && st_ts > issue_ep
            {
                return Err(ModelError::InvalidInput(format!(
                    "causal checkpoint violation: state_timestamp_utc ({st_ts}) > issue_time_utc ({issue_ep})"
                )));
            }
            if let Some(cut_ts) = ckpt.input_cutoff_utc
                && cut_ts > issue_ep
            {
                return Err(ModelError::InvalidInput(format!(
                    "causal checkpoint violation: input_cutoff_utc ({cut_ts}) > issue_time_utc ({issue_ep})"
                )));
            }
        }
        if strict {
            if let Some(expected_basin) = &spec.basin_id
                && ckpt.basin_id.as_deref() != Some(expected_basin.as_str())
            {
                return Err(ModelError::InvalidInput(format!(
                    "checkpoint basin_id mismatch: got {:?}, expected '{}'",
                    ckpt.basin_id, expected_basin
                )));
            }
            let expected_geom = spec
                .geometry_revision
                .as_deref()
                .unwrap_or(spec.atlas_release.as_str());
            if let Some(got_geom) = ckpt.geometry_revision.as_deref()
                && got_geom != expected_geom
            {
                return Err(ModelError::InvalidInput(format!(
                    "checkpoint geometry_revision mismatch: got '{got_geom}', expected '{expected_geom}'"
                )));
            } else if spec.strict_causal_checkpoint && ckpt.geometry_revision.is_none() {
                return Err(ModelError::InvalidInput(
                    "strict causal checkpoint requires geometry_revision".to_owned(),
                ));
            }
            if let Some(got_param) = ckpt.parameter_revision.as_deref()
                && got_param != spec.parameter_revision.as_str()
            {
                return Err(ModelError::InvalidInput(format!(
                    "checkpoint parameter_revision mismatch: got '{got_param}', expected '{}'",
                    spec.parameter_revision
                )));
            }
            if let Some(recorded_hash) = ckpt.content_sha256.as_deref() {
                let actual_hash = compute_checkpoint_sha256(ckpt);
                if !recorded_hash.eq_ignore_ascii_case(&actual_hash) {
                    return Err(ModelError::InvalidInput(format!(
                        "checkpoint content_sha256 mismatch: recorded '{recorded_hash}', computed '{actual_hash}'"
                    )));
                }
            } else if spec.strict_causal_checkpoint {
                return Err(ModelError::InvalidInput(
                    "strict causal checkpoint requires content_sha256".to_owned(),
                ));
            }
        }
    }
    let n_units = spec.catchment_configs.len();
    let n_steps = spec.forcing_rain_m_per_s.len();
    if spec.forcing_pet_m_per_s.len() != n_steps {
        return Err(ModelError::InvalidInput(
            "forcing_rain_m_per_s and forcing_pet_m_per_s step counts must match".to_owned(),
        ));
    }
    for (s, (r_row, p_row)) in spec
        .forcing_rain_m_per_s
        .iter()
        .zip(spec.forcing_pet_m_per_s.iter())
        .enumerate()
    {
        if r_row.len() != n_units || p_row.len() != n_units {
            return Err(ModelError::InvalidInput(format!(
                "forcing row {s} length must match catchment_configs length ({n_units})"
            )));
        }
    }

    let branch_cell_counts: Vec<usize> = spec
        .hydraulic_spec
        .network
        .branches
        .iter()
        .map(|b| b.cells.len())
        .collect();
    if let Some(op) = &spec.reach_operator {
        op.validate(&branch_cell_counts)
            .map_err(ModelError::InvalidInput)?;
    }

    let mut net_spec = spec.hydraulic_spec.clone();
    if let Some(ckpt) = spec
        .initial_checkpoint
        .as_ref()
        .and_then(|c| c.network_checkpoint.as_ref())
    {
        net_spec.initial_checkpoint = Some(ckpt.clone());
    }
    let nb = net_spec.network.branches.len();
    if net_spec.run_runoff_q_m3_s.len() < n_steps {
        net_spec.run_runoff_q_m3_s.resize_with(n_steps, || {
            branch_cell_counts.iter().map(|&c| vec![0.0; c]).collect()
        });
    }

    let mut models: Vec<CatchmentHydrologyModel> = Vec::with_capacity(n_units);
    let mut trib_ckpts: Vec<CatchmentUnitCheckpoint> = Vec::with_capacity(n_units);
    for cfg in &spec.catchment_configs {
        let prev = spec
            .initial_checkpoint
            .as_ref()
            .and_then(|c| c.catchment_units.iter().find(|u| u.id == cfg.id));
        let state = prev.map(|p| p.state.clone()).unwrap_or_default();
        let nash_storages_m3 = match (&cfg.tributary_routing, prev) {
            (_, Some(p)) if !p.nash_storages_m3.is_empty() => p.nash_storages_m3.clone(),
            (Some(TributaryRoutingSpec::NashCascade { n_reservoirs, .. }), _) => {
                vec![0.0; (*n_reservoirs).max(1)]
            }
            (Some(TributaryRoutingSpec::LinearReservoir { .. }), _) => vec![0.0; 1],
            _ => Vec::new(),
        };
        models.push(CatchmentHydrologyModel::new(
            cfg.params.clone(),
            state.clone(),
            cfg.destination.clone(),
        ));
        trib_ckpts.push(CatchmentUnitCheckpoint {
            id: cfg.id.clone(),
            state,
            nash_storages_m3,
            mc_prev_inflow_m3_per_s: prev.map(|p| p.mc_prev_inflow_m3_per_s).unwrap_or(0.0),
            mc_prev_outflow_m3_per_s: prev.map(|p| p.mc_prev_outflow_m3_per_s).unwrap_or(0.0),
            mc_storage_m3: prev.map(|p| p.mc_storage_m3).unwrap_or(0.0),
        });
    }

    let mut total_rain_m3 = 0.0_f64;
    let mut total_et_m3 = 0.0_f64;
    let mut total_infiltration_m3 = 0.0_f64;
    let mut total_routed_m3 = 0.0_f64;
    let mut total_accepted_hydraulic_inflow_m3 = 0.0_f64;
    let mut total_direct_hydraulic_inflow_m3 = 0.0_f64;
    let mut total_reduced_tributary_outflow_m3 = 0.0_f64;
    let mut total_urban_drainage_m3 = 0.0_f64;
    let mut total_coastal_drainage_m3 = 0.0_f64;
    let mut total_external_domain_m3 = 0.0_f64;
    let mut total_unresolved_m3 = 0.0_f64;
    let mut max_abs_residual_m3 = 0.0_f64;

    for step_idx in 0..n_steps {
        for u_idx in 0..n_units {
            let cfg = &spec.catchment_configs[u_idx];
            let out = models[u_idx].step(
                spec.forcing_rain_m_per_s[step_idx][u_idx],
                spec.forcing_pet_m_per_s[step_idx][u_idx],
                spec.dt_s,
            );
            total_rain_m3 += out.rain_volume_m3;
            total_et_m3 += out.et_volume_m3;
            total_infiltration_m3 += out.infiltration_volume_m3;
            if out.balance_residual_m3.abs() > max_abs_residual_m3 {
                max_abs_residual_m3 = out.balance_residual_m3.abs();
            }

            let routed_vol = match &cfg.tributary_routing {
                Some(TributaryRoutingSpec::LinearReservoir { k_s }) => {
                    let s0 = trib_ckpts[u_idx]
                        .nash_storages_m3
                        .first()
                        .copied()
                        .unwrap_or(0.0);
                    let (s1, v_out) =
                        step_linear_reservoir(s0, out.outflow_discharge_m3_per_s, *k_s, spec.dt_s);
                    if trib_ckpts[u_idx].nash_storages_m3.is_empty() {
                        trib_ckpts[u_idx].nash_storages_m3.push(s1);
                    } else {
                        trib_ckpts[u_idx].nash_storages_m3[0] = s1;
                    }
                    v_out
                }
                Some(TributaryRoutingSpec::NashCascade { k_s, .. }) => step_nash_cascade(
                    &mut trib_ckpts[u_idx].nash_storages_m3,
                    out.outflow_discharge_m3_per_s,
                    *k_s,
                    spec.dt_s,
                ),
                Some(TributaryRoutingSpec::MuskingumCunge { k_s, x }) => {
                    let (q_out, s_next, v_out) = step_muskingum_cunge(
                        trib_ckpts[u_idx].mc_prev_inflow_m3_per_s,
                        out.outflow_discharge_m3_per_s,
                        trib_ckpts[u_idx].mc_prev_outflow_m3_per_s,
                        trib_ckpts[u_idx].mc_storage_m3,
                        *k_s,
                        *x,
                        spec.dt_s,
                    );
                    trib_ckpts[u_idx].mc_prev_inflow_m3_per_s = out.outflow_discharge_m3_per_s;
                    trib_ckpts[u_idx].mc_prev_outflow_m3_per_s = q_out;
                    trib_ckpts[u_idx].mc_storage_m3 = s_next;
                    v_out
                }
                None => out.outflow_volume_m3,
            };
            let routed_q = routed_vol / spec.dt_s;
            total_routed_m3 += routed_vol;

            match &cfg.destination {
                RunoffDestination::HydraulicCell { branch, cell } => {
                    if let Some(op) = &spec.reach_operator {
                        let mapped = op.map_reach_discharges_to_cells(&[(cfg.id.as_str(), routed_q)]);
                        if !mapped.cell_discharges.is_empty() {
                            for (&(bi, ci), &q_part) in &mapped.cell_discharges {
                                net_spec.run_runoff_q_m3_s[step_idx][bi][ci] += q_part;
                                let v_part = q_part * spec.dt_s;
                                total_direct_hydraulic_inflow_m3 += v_part;
                                total_accepted_hydraulic_inflow_m3 += v_part;
                            }
                            if mapped.unmapped_discharge_m3_per_s > 0.0 {
                                total_unresolved_m3 += mapped.unmapped_discharge_m3_per_s * spec.dt_s;
                            }
                            continue;
                        }
                    }
                    if *branch < nb && *cell < branch_cell_counts[*branch] {
                        net_spec.run_runoff_q_m3_s[step_idx][*branch][*cell] += routed_q;
                        total_direct_hydraulic_inflow_m3 += routed_vol;
                        total_accepted_hydraulic_inflow_m3 += routed_vol;
                    } else {
                        total_unresolved_m3 += routed_vol;
                    }
                }
                RunoffDestination::ReducedTributary { tributary } => {
                    total_reduced_tributary_outflow_m3 += routed_vol;
                    if let Some(op) = &spec.reach_operator {
                        let mut mapped =
                            op.map_reach_discharges_to_cells(&[(cfg.id.as_str(), routed_q)]);
                        if mapped.cell_discharges.is_empty() {
                            mapped =
                                op.map_reach_discharges_to_cells(&[(tributary.as_str(), routed_q)]);
                        }
                        if !mapped.cell_discharges.is_empty() {
                            for (&(bi, ci), &q_part) in &mapped.cell_discharges {
                                net_spec.run_runoff_q_m3_s[step_idx][bi][ci] += q_part;
                                total_accepted_hydraulic_inflow_m3 += q_part * spec.dt_s;
                            }
                            if mapped.unmapped_discharge_m3_per_s > 0.0 {
                                total_unresolved_m3 += mapped.unmapped_discharge_m3_per_s * spec.dt_s;
                            }
                            continue;
                        }
                    }
                    if let Some((branch, cell)) = cfg.receiving_hydraulic_cell {
                        if branch < nb && cell < branch_cell_counts[branch] {
                            net_spec.run_runoff_q_m3_s[step_idx][branch][cell] += routed_q;
                            total_accepted_hydraulic_inflow_m3 += routed_vol;
                        } else {
                            total_unresolved_m3 += routed_vol;
                        }
                    } else {
                        total_unresolved_m3 += routed_vol;
                    }
                }
                RunoffDestination::UrbanDrainage { .. } => {
                    total_urban_drainage_m3 += routed_vol;
                }
                RunoffDestination::DirectCoastalDrainage => {
                    total_coastal_drainage_m3 += routed_vol;
                }
                RunoffDestination::ExternalDomain => {
                    total_external_domain_m3 += routed_vol;
                }
                RunoffDestination::Unresolved => {
                    total_unresolved_m3 += routed_vol;
                }
            }
        }
    }

    for (u_idx, model) in models.iter().enumerate() {
        trib_ckpts[u_idx].state = model.state.clone();
    }

    let network_report = run_river_network(&net_spec)?;
    let mut hydrology_checkpoint = ForecastCheckpoint {
        catchment_units: trib_ckpts,
        network_checkpoint: Some(network_report.final_checkpoint.clone()),
        basin_id: spec.basin_id.clone(),
        state_timestamp_utc: parse_utc_epoch_s(&spec.issue_time_utc)
            .map(|t| t + spec.horizon_s.round() as i64),
        input_cutoff_utc: parse_utc_epoch_s(&spec.observation_cutoff_utc),
        geometry_revision: Some(
            spec.geometry_revision
                .clone()
                .unwrap_or_else(|| spec.atlas_release.clone()),
        ),
        parameter_revision: Some(spec.parameter_revision.clone()),
        content_sha256: None,
    };
    hydrology_checkpoint.content_sha256 = Some(compute_checkpoint_sha256(&hydrology_checkpoint));

    let total_external_and_coastal_m3 =
        total_urban_drainage_m3 + total_coastal_drainage_m3 + total_external_domain_m3;
    let allocation_residual_m3 = total_routed_m3
        - (total_accepted_hydraulic_inflow_m3
            + total_external_and_coastal_m3
            + total_unresolved_m3);

    Ok(ForecastRunReport {
        issue_time_utc: spec.issue_time_utc.clone(),
        observation_cutoff_utc: spec.observation_cutoff_utc.clone(),
        horizon_s: spec.horizon_s,
        atlas_release: spec.atlas_release.clone(),
        forcing_revision: spec.forcing_revision.clone(),
        parameter_revision: spec.parameter_revision.clone(),
        total_rain_m3,
        total_et_m3,
        total_infiltration_m3,
        total_routed_m3,
        total_accepted_hydraulic_inflow_m3,
        total_external_and_coastal_m3,
        total_direct_hydraulic_inflow_m3,
        total_reduced_tributary_outflow_m3,
        total_urban_drainage_m3,
        total_coastal_drainage_m3,
        total_external_domain_m3,
        total_unresolved_m3,
        allocation_residual_m3,
        catchment_balance_residual_m3: max_abs_residual_m3,
        hydrology_checkpoint,
        network_report,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catchment_hydrology::CatchmentParams;
    use crate::reach_extract::{HydraulicGeometryConfig, extract_river_network};
    use crate::spec::GroundwaterSpec;
    use arus_domain::{GridSpec, SpatialReference};
    use arus_geo::TerrainGrid;

    fn tiny_network_spec(n_steps: usize, dt_s: f64) -> RiverNetworkSpec {
        let cols = 10;
        let rows = 5;
        let mut cells = vec![None; cols * rows];
        for r in 0..rows {
            for c in 0..cols {
                let z = 30.0 - 2.0 * c as f64 + 3.0 * (r as f64 - 2.0).abs();
                cells[r * cols + c] = Some(z.max(1.0));
            }
        }
        let terrain = TerrainGrid::new(
            GridSpec {
                columns: cols,
                rows,
                dx_m: 1_000.0,
                dy_m: 1_000.0,
            },
            SpatialReference {
                projected_crs: "EPSG:3857".to_owned(),
                vertical_datum: "MSL".to_owned(),
                origin_m: [0.0, 0.0],
            },
            "forecast-runner-test",
            cells,
        )
        .unwrap();
        let cfg = HydraulicGeometryConfig {
            min_drainage_area_km2: 5.0,
            ..HydraulicGeometryConfig::default()
        };
        let network = extract_river_network(&terrain, &cfg).expect("network extraction");
        let n_2d = cols * rows;
        let z_vals: Vec<f64> = terrain.cells().iter().map(|z| z.unwrap_or(0.0)).collect();
        let runoff: Vec<Vec<Vec<f64>>> = (0..n_steps)
            .map(|_| {
                network
                    .branches
                    .iter()
                    .map(|b| vec![0.0; b.cells.len()])
                    .collect()
            })
            .collect();
        RiverNetworkSpec {
            terrain,
            groundwater: GroundwaterSpec {
                aquifer_bottom_m: z_vals.iter().map(|&z| z - 12.0).collect(),
                specific_yield: vec![0.15; n_2d],
                hydraulic_conductivity_m_per_s: vec![2e-4; n_2d],
                surface_leakance_per_s: vec![1e-6; n_2d],
                recharge_fraction: 1.0,
                initial_head_m: Some(z_vals.iter().map(|&z| z - 1.5).collect()),
                constant_head_m: None,
                allow_losing_seepage: false,
                step_interval_s: 0.0,
                root_zone: None,
            },
            network,
            downstream_stage_m: 10.0,
            spin_up_infiltration_m: vec![vec![0.0; n_2d]; 1],
            spin_up_pet_m: vec![vec![0.0; n_2d]; 1],
            spin_up_dt_s: 3_600.0,
            run_infiltration_m: vec![vec![0.0; n_2d]; n_steps],
            run_pet_m: vec![vec![0.0; n_2d]; n_steps],
            run_runoff_q_m3_s: runoff,
            run_dt_s: dt_s,
            junction_sync_dt_s: None,
            downstream_stage_series_m: None,
            enable_trunk_floodplain_spill: false,
            probe_cells: vec![(0, 0)],
            controlled_releases: Vec::new(),
            initial_checkpoint: None,
            surface_frame_stride_steps: None,
            run_surface_rain_m_per_s: None,
            initial_stage_anchors: Vec::new(),
            coastal_hat_m: None,
            bank_interfaces: Vec::new(),
            signed_interface_q_m3_s: Vec::new(),
            max_substep_s: None,
        }
    }

    #[test]
    fn forecast_runner_routes_destinations_separately_and_preserves_signed_intervals() {
        let dt_s = 1_800.0;
        let n_steps = 4;
        let spec = ForecastRunSpec {
            issue_time_utc: "2027-01-01T00:00:00Z".to_owned(),
            observation_cutoff_utc: "2027-01-01T00:00:00Z".to_owned(),
            horizon_s: dt_s * n_steps as f64,
            dt_s,
            atlas_release: "rel-test".to_owned(),
            forcing_revision: "f1".to_owned(),
            parameter_revision: "p1".to_owned(),
            basin_id: None,
            geometry_revision: None,
            strict_causal_checkpoint: false,
            initial_checkpoint: None,
            catchment_configs: vec![
                CatchmentUnitConfig {
                    id: "direct_u".to_owned(),
                    params: CatchmentParams::default(),
                    destination: RunoffDestination::HydraulicCell { branch: 0, cell: 0 },
                    tributary_routing: None,
                    receiving_hydraulic_cell: None,
                },
                CatchmentUnitConfig {
                    id: "trib_u".to_owned(),
                    params: CatchmentParams::default(),
                    destination: RunoffDestination::ReducedTributary {
                        tributary: "trib_1".to_owned(),
                    },
                    tributary_routing: Some(TributaryRoutingSpec::NashCascade {
                        n_reservoirs: 2,
                        k_s: 900.0,
                    }),
                    receiving_hydraulic_cell: Some((0, 0)),
                },
                CatchmentUnitConfig {
                    id: "coastal_u".to_owned(),
                    params: CatchmentParams::default(),
                    destination: RunoffDestination::DirectCoastalDrainage,
                    tributary_routing: None,
                    receiving_hydraulic_cell: None,
                },
            ],
            forcing_rain_m_per_s: vec![vec![2e-5, 2e-5, 2e-5]; n_steps],
            forcing_pet_m_per_s: vec![vec![0.0, 0.0, 0.0]; n_steps],
            reach_operator: None,
            hydraulic_spec: tiny_network_spec(n_steps, dt_s),
        };
        let report = run_forecast_spec(&spec).expect("run forecast spec");
        assert!(report.total_direct_hydraulic_inflow_m3 > 0.0);
        assert!(report.total_reduced_tributary_outflow_m3 > 0.0);
        assert!(report.total_coastal_drainage_m3 > 0.0);
        assert!(report.catchment_balance_residual_m3 < 1e-8);
        assert!(report.allocation_residual_m3.abs() < 1e-6);
        assert!(!report.network_report.branches.is_empty());
        let br = &report.network_report.branches[0];
        assert_eq!(br.interval_signed_outflow_m3.len(), n_steps);
        let sum_iv: f64 = br.interval_signed_outflow_m3.iter().sum();
        assert!((sum_iv - br.signed_total_outflow_m3).abs() < 1e-9);
    }

    #[test]
    fn reach_operator_weights_shift_hydraulic_cells_and_unmapped_tributary_is_unresolved() {
        let dt_s = 1_800.0;
        let n_steps = 4;
        let base_net = tiny_network_spec(n_steps, dt_s);
        let last_cell = base_net.network.branches[0].cells.len() - 1;

        let make_op = |cell_idx: usize| ReachSolverOperator {
            schema_version: "arus.reach_solver_operator.v1".to_owned(),
            graph_revision: "g1".to_owned(),
            terrain_revision: "t1".to_owned(),
            solver_revision: "s1".to_owned(),
            reach_ids: vec!["direct_u".to_owned()],
            row_offsets: vec![0, 1],
            branch_indices: vec![0],
            cell_indices: vec![cell_idx],
            weights: vec![1.0],
            unresolved_reach_ids: Vec::new(),
        };

        let build_spec = |op: ReachSolverOperator| ForecastRunSpec {
            issue_time_utc: "2027-01-01T00:00:00Z".to_owned(),
            observation_cutoff_utc: "2027-01-01T00:00:00Z".to_owned(),
            horizon_s: dt_s * n_steps as f64,
            dt_s,
            atlas_release: "rel-test".to_owned(),
            forcing_revision: "f1".to_owned(),
            parameter_revision: "p1".to_owned(),
            basin_id: None,
            geometry_revision: None,
            strict_causal_checkpoint: false,
            initial_checkpoint: None,
            catchment_configs: vec![
                CatchmentUnitConfig {
                    id: "direct_u".to_owned(),
                    params: CatchmentParams::default(),
                    destination: RunoffDestination::HydraulicCell { branch: 0, cell: 0 },
                    tributary_routing: None,
                    receiving_hydraulic_cell: None,
                },
                CatchmentUnitConfig {
                    id: "unmapped_trib".to_owned(),
                    params: CatchmentParams::default(),
                    destination: RunoffDestination::ReducedTributary {
                        tributary: "orphan_trib".to_owned(),
                    },
                    tributary_routing: None,
                    receiving_hydraulic_cell: None,
                },
            ],
            forcing_rain_m_per_s: vec![vec![3e-5, 2e-5]; n_steps],
            forcing_pet_m_per_s: vec![vec![0.0, 0.0]; n_steps],
            reach_operator: Some(op),
            hydraulic_spec: base_net.clone(),
        };

        let rep_head = run_forecast_spec(&build_spec(make_op(0))).expect("head run");
        let rep_tail = run_forecast_spec(&build_spec(make_op(last_cell))).expect("tail run");

        // Unmapped ReducedTributary moves 100% into total_unresolved_m3 with zero allocation residual.
        assert!(rep_head.total_reduced_tributary_outflow_m3 > 0.0);
        assert!(
            (rep_head.total_unresolved_m3 - rep_head.total_reduced_tributary_outflow_m3).abs()
                < 1e-6
        );
        assert!(rep_head.allocation_residual_m3.abs() < 1e-6);
        assert!(rep_tail.allocation_residual_m3.abs() < 1e-6);

        // Changing reach_operator target cell shifts outlet discharge Q(t) and outflow volume.
        let q_head = rep_head.network_report.branches[0].final_cells[last_cell].discharge_m3_per_s;
        let q_tail = rep_tail.network_report.branches[0].final_cells[last_cell].discharge_m3_per_s;
        assert!(
            (q_head - q_tail).abs() > 1e-3,
            "expected reach_operator weight shift to alter downstream Q: head={q_head} vs tail={q_tail}"
        );
    }

    #[test]
    fn hydrology_ref_executes_deterministic_sequence() {
        let input = HydrologyRefInput {
            params: CatchmentParams::default(),
            initial_state: CatchmentState::default(),
            dt_s: 900.0,
            rain_m_per_s: vec![0.0, 2e-5, 2e-5, 0.0],
            pet_m_per_s: vec![0.0; 4],
        };
        let out = run_hydrology_ref(&input).expect("run hydrology ref");
        assert_eq!(out.steps.len(), 4);
        for s in &out.steps {
            assert!(s.balance_residual_m3.abs() < 1e-8);
        }
    }

    #[test]
    fn coastal_routing_dag_closes_mass_balance_to_machine_precision() {
        let spec = CoastalRoutingSpec {
            dt_s: 3_600.0,
            reaches: vec![
                CoastalReachRoutingSpec {
                    reach_id: "head_a".to_owned(),
                    downstream_reach_id: Some("estuary".to_owned()),
                    k_reservoir_s: 7_200.0,
                    area_m2: 12_000_000.0,
                    initial_storage_m3: 1_000.0,
                    inflow_m3_per_s: vec![4.0, 10.0, 2.0, 0.0],
                    hydrology: None,
                },
                CoastalReachRoutingSpec {
                    reach_id: "head_b".to_owned(),
                    downstream_reach_id: Some("estuary".to_owned()),
                    k_reservoir_s: 5_400.0,
                    area_m2: 8_000_000.0,
                    initial_storage_m3: 500.0,
                    inflow_m3_per_s: vec![3.0, 6.0, 1.0, 0.0],
                    hydrology: None,
                },
                CoastalReachRoutingSpec {
                    reach_id: "estuary".to_owned(),
                    downstream_reach_id: None,
                    k_reservoir_s: 3_600.0,
                    area_m2: 15_000_000.0,
                    initial_storage_m3: 2_000.0,
                    inflow_m3_per_s: vec![1.0, 5.0, 2.0, 0.5],
                    hydrology: None,
                },
            ],
        };
        let report = run_coastal_routing(&spec).expect("coastal routing dag");
        assert_eq!(report.executed_reach_count, 3);
        assert!((report.executed_area_m2 - 35_000_000.0).abs() < 1e-6);
        assert!(report.total_terminal_discharge_m3 > 0.0);
        assert_eq!(report.total_unresolved_m3, 0.0);
        assert!(
            report.mass_balance_rel_err < 1e-12,
            "rel err too large: {}",
            report.mass_balance_rel_err
        );
    }

    #[test]
    fn coastal_routing_with_continuous_hydrology_closes_and_attenuates_direct_rain() {
        let dt_s = 3_600.0;
        let rain = vec![0.0, 2.0e-5, 2.0e-5, 0.0, 0.0, 0.0];
        let pet = vec![1.0e-7; 6];
        let area_m2 = 10_000_000.0;
        let params = CatchmentParams {
            area_m2,
            ..CatchmentParams::default()
        };
        let direct_spec = CoastalRoutingSpec {
            dt_s,
            reaches: vec![CoastalReachRoutingSpec {
                reach_id: "coast_0".to_owned(),
                downstream_reach_id: None,
                k_reservoir_s: 7_200.0,
                area_m2,
                initial_storage_m3: 0.0,
                inflow_m3_per_s: rain.iter().map(|&r| r * area_m2).collect(),
                hydrology: None,
            }],
        };
        let hydro_spec = CoastalRoutingSpec {
            dt_s,
            reaches: vec![CoastalReachRoutingSpec {
                reach_id: "coast_0".to_owned(),
                downstream_reach_id: None,
                k_reservoir_s: 7_200.0,
                area_m2,
                initial_storage_m3: 0.0,
                inflow_m3_per_s: Vec::new(),
                hydrology: Some(CoastalHydrologyInput {
                    params,
                    initial_state: CatchmentState::default(),
                    rain_m_per_s: rain,
                    pet_m_per_s: pet,
                }),
            }],
        };
        let rep_direct = run_coastal_routing(&direct_spec).expect("direct run");
        let rep_hydro = run_coastal_routing(&hydro_spec).expect("hydro run");
        assert_eq!(rep_hydro.hydrology_executed_reach_count, 1);
        assert!((rep_hydro.hydrology_executed_area_m2 - area_m2).abs() < 1e-6);
        assert!(rep_hydro.total_gross_rain_m3 > 0.0);
        assert!(rep_hydro.total_infiltration_m3 > 0.0);
        assert!(
            rep_hydro.total_terminal_discharge_m3 < rep_direct.total_terminal_discharge_m3,
            "continuous hydrology must attenuate terminal discharge vs 100% direct rain"
        );
        assert!(
            rep_hydro.mass_balance_rel_err < 1e-10,
            "hydro coastal mass balance rel err too large: {}",
            rep_hydro.mass_balance_rel_err
        );
    }

    #[test]
    fn forecast_runner_rejects_future_causal_checkpoint() {
        let dt_s = 1_800.0;
        let issue_epoch = parse_utc_epoch_s("2027-01-01T00:00:00Z").expect("parse");
        let base_spec = |ckpt: ForecastCheckpoint| ForecastRunSpec {
            issue_time_utc: "2027-01-01T00:00:00Z".to_owned(),
            observation_cutoff_utc: "2027-01-01T00:00:00Z".to_owned(),
            horizon_s: dt_s,
            dt_s,
            atlas_release: "rel-test".to_owned(),
            forcing_revision: "f1".to_owned(),
            parameter_revision: "p1".to_owned(),
            basin_id: Some("basin-a".to_owned()),
            geometry_revision: Some("geom-v1".to_owned()),
            strict_causal_checkpoint: true,
            initial_checkpoint: Some(ckpt),
            catchment_configs: Vec::new(),
            forcing_rain_m_per_s: vec![Vec::new()],
            forcing_pet_m_per_s: vec![Vec::new()],
            reach_operator: None,
            hydraulic_spec: tiny_network_spec(1, dt_s),
        };

        let make_valid = || {
            let mut c = ForecastCheckpoint {
                catchment_units: Vec::new(),
                network_checkpoint: None,
                basin_id: Some("basin-a".to_owned()),
                state_timestamp_utc: Some(issue_epoch),
                input_cutoff_utc: Some(issue_epoch),
                geometry_revision: Some("geom-v1".to_owned()),
                parameter_revision: Some("p1".to_owned()),
                content_sha256: None,
            };
            c.content_sha256 = Some(compute_checkpoint_sha256(&c));
            c
        };

        // 0. Valid solver-stamped checkpoint succeeds across full JSON round-trip.
        let ok_rep = run_forecast_spec(&base_spec(make_valid())).expect("valid ckpt");
        assert!(ok_rep.hydrology_checkpoint.content_sha256.is_some());
        let raw_json =
            serde_json::to_string(&ok_rep.hydrology_checkpoint).expect("serialize ckpt");
        let roundtripped: ForecastCheckpoint =
            serde_json::from_str(&raw_json).expect("deserialize ckpt");
        let mut follow_spec = base_spec(roundtripped);
        follow_spec.issue_time_utc = "2027-01-01T01:00:00Z".to_owned();
        follow_spec.observation_cutoff_utc = "2027-01-01T01:00:00Z".to_owned();
        run_forecast_spec(&follow_spec).expect("json roundtrip ckpt must pass strict check");

        // 1. Future state_timestamp_utc rejected.
        let mut c1 = make_valid();
        c1.state_timestamp_utc = Some(issue_epoch + 3_600);
        c1.content_sha256 = Some(compute_checkpoint_sha256(&c1));
        assert!(run_forecast_spec(&base_spec(c1)).is_err());

        // 2. Relabeled timestamp without matching SHA256 rejected.
        let mut c2 = make_valid();
        c2.state_timestamp_utc = Some(issue_epoch - 3_600);
        assert!(run_forecast_spec(&base_spec(c2)).is_err());

        // 3. Basin mismatch rejected.
        let mut c3 = make_valid();
        c3.basin_id = Some("basin-other".to_owned());
        c3.content_sha256 = Some(compute_checkpoint_sha256(&c3));
        assert!(run_forecast_spec(&base_spec(c3)).is_err());

        // 4. Geometry revision mismatch rejected.
        let mut c4 = make_valid();
        c4.geometry_revision = Some("geom-v2".to_owned());
        c4.content_sha256 = Some(compute_checkpoint_sha256(&c4));
        assert!(run_forecast_spec(&base_spec(c4)).is_err());

        // 5. Missing state_timestamp_utc rejected under strict mode.
        let mut c5 = make_valid();
        c5.state_timestamp_utc = None;
        c5.content_sha256 = Some(compute_checkpoint_sha256(&c5));
        assert!(run_forecast_spec(&base_spec(c5)).is_err());

        // 6. Corrupted content while retaining original SHA256 rejected.
        let mut c6 = make_valid();
        c6.catchment_units.push(CatchmentUnitCheckpoint {
            id: "tampered".to_owned(),
            state: CatchmentState::default(),
            nash_storages_m3: Vec::new(),
            mc_prev_inflow_m3_per_s: 0.0,
            mc_prev_outflow_m3_per_s: 0.0,
            mc_storage_m3: 0.0,
        });
        assert!(run_forecast_spec(&base_spec(c6)).is_err());
    }
}
