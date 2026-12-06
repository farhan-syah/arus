//! Fast 30 m Local-Inertial 2D Shallow Water (Bates et al., 2010) pluvial flash-flood solver (`FF1`).
//!
//! Solves exact mass-conserving 2D momentum + continuity with semi-implicit Manning friction,
//! adaptive CFL time-stepping, open free-outflow boundaries, and urban storm-drainage loss.

use std::cmp::Ordering;
use std::collections::BinaryHeap;
use std::fs;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Instant;

use rayon::prelude::*;
use serde::{Deserialize, Serialize};

const G: f32 = 9.80665;
const H_DRY: f32 = 1e-4;
const MM_HR_TO_M_S: f32 = 1.0 / 3_600_000.0;

#[derive(Debug, Clone, Deserialize)]
struct RainStop {
    start_s: f32,
    end_s: f32,
    rain_mm_hr: f32,
    /// Optional bilinear corner rates `[nw, ne, sw, se]` in mm/hr for spatial QPF interpolation.
    #[serde(default)]
    corner_rain_mm_hr: Option<[f32; 4]>,
}

#[derive(Debug, Clone, Deserialize)]
struct TailwaterStop {
    start_s: f32,
    end_s: f32,
    stage_m: f32,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum HydraulicStructure {
    Levee {
        face_pairs: Vec<(usize, usize)>,
        crest_z_m: f32,
    },
    Culvert {
        cell_a: usize,
        cell_b: usize,
        invert_z_m: f32,
        width_m: f32,
        height_m: f32,
        #[serde(default = "default_cd")]
        discharge_coeff: f32,
    },
    FlapGate {
        cell: usize,
        invert_z_m: f32,
        width_m: f32,
        #[serde(default)]
        forced_closed: bool,
    },
    Pump {
        cell: usize,
        capacity_m3_s: f32,
        #[serde(default = "default_pump_on")]
        on_depth_m: f32,
        #[serde(default)]
        offline: bool,
    },
    RetentionPond {
        cells: Vec<usize>,
        excavate_m: f32,
    },
    /// 1D-to-2D river overbank / tributary spill inflow distributed across `cells` during `[start_s, end_s)`.
    Inflow {
        cells: Vec<usize>,
        q_m3_s: f32,
        #[serde(default)]
        start_s: f32,
        #[serde(default = "default_inflow_end")]
        end_s: f32,
    },
    /// Head-driven broad-crested overbank weir with Villemonte (1947) submergence between 1D river stage and 2D floodplain.
    OverbankWeir {
        cells: Vec<usize>,
        river_wse_m: f32,
        crest_z_m: f32,
        length_m: f32,
        #[serde(default)]
        start_s: f32,
        #[serde(default = "default_inflow_end")]
        end_s: f32,
    },
}

const fn default_inflow_end() -> f32 {
    1.0e9
}

const fn default_cd() -> f32 {
    0.62
}
const fn default_pump_on() -> f32 {
    0.15
}

#[derive(Debug, Clone, Deserialize)]
struct Ff1Spec {
    cols: usize,
    rows: usize,
    dx_m: f32,
    #[serde(default = "default_manning")]
    manning_n: f32,
    #[serde(default = "default_drain")]
    drain_mm_hr: f32,
    /// Antecedent soil saturation fraction (`0.0` = dry, `1.0` = fully saturated, derived from rolling R1 API).
    #[serde(default = "default_s1")]
    s1_saturation: f32,
    /// Optional per-cell effective loss rate (infiltration + storm drainage, mm/hr) combining S1 + U1.
    #[serde(default)]
    drain_mm_hr_grid: Option<Vec<f32>>,
    /// Optional per-cell Manning roughness `n` combining U1 land cover.
    #[serde(default)]
    manning_n_grid: Option<Vec<f32>>,
    /// Optional per-cell static waterbody/detention-pond mask (`1` = lake/basin/pond, excluded from street flood output).
    #[serde(default)]
    water_mask: Option<Vec<u8>>,
    /// Optional per-cell sub-grid channel mask (`0` = land, `1` = stream/drain, `2` = river/canal).
    /// Enables Neal et al. (2012) sub-grid channel conveyance and strict overbank-only flood depth reporting.
    #[serde(default)]
    channel_mask: Option<Vec<u8>>,
    /// Optional per-cell sub-grid channel width `w_c` (m) for Neal et al. (2012) sub-grid channel (`0` = land).
    #[serde(default)]
    channel_width_m: Option<Vec<f32>>,
    /// Optional per-cell sub-grid channel bed elevation `z_bed` (m MSL).
    #[serde(default)]
    channel_bed_z_m: Option<Vec<f32>>,
    /// Optional per-cell sub-grid channel bank crest elevation `z_bank` (m MSL).
    #[serde(default)]
    channel_bank_z_m: Option<Vec<f32>>,
    /// Optional per-cell sub-grid channel Manning roughness `n_c` (defaults to 0.030).
    #[serde(default)]
    channel_manning_n: Option<Vec<f32>>,
    #[serde(default = "default_duration")]
    duration_s: f32,
    #[serde(default = "default_threshold")]
    threshold_m: f32,
    #[serde(default = "default_clean_pits")]
    clean_isolated_pits: bool,
    /// Optional time-varying tailwater/tide/river stage (m MSL) at domain perimeter & drainage outfalls.
    #[serde(default)]
    tailwater_stops: Vec<TailwaterStop>,
    /// Optional sub-grid hydraulic structures (`ST1`: levees, culverts, flap-gates, pumps, retention ponds).
    #[serde(default)]
    structures: Vec<HydraulicStructure>,
    /// Optional interval (seconds, e.g. 3600.0) to record intermediate 2D depth snapshots across Obs->Forecast.
    #[serde(default)]
    snapshot_interval_s: Option<f32>,
    /// Optional downstream coastal outfall invert elevation (m MSL) for catchment-wide tidal drainage lock.
    #[serde(default)]
    outfall_invert_z_m: Option<f32>,
    /// Enable dynamic time-varying S1 soil saturation evolution across multi-day (+144h) runs.
    #[serde(default = "default_dynamic_s1")]
    dynamic_s1: bool,
    /// Mask open-sea cells (z <= 0.15 m connected to domain edge) out of land flood depth output.
    #[serde(default = "default_mask_ocean")]
    mask_ocean: bool,
    /// Optional local coastal storm-surge crest elevation (m MSL) above astronomical HAT.
    /// When `mask_ocean` is `true`, tailwater below this crest acts only as a downstream
    /// backwater/outfall-head boundary; ocean inflow occurs only when tailwater exceeds it.
    #[serde(default)]
    coastal_surge_crest_m: Option<f32>,
    z_m: Vec<f32>,
    stops: Vec<RainStop>,
}

const fn default_dynamic_s1() -> bool {
    true
}
const fn default_mask_ocean() -> bool {
    true
}

const fn default_manning() -> f32 {
    0.035
}
const fn default_drain() -> f32 {
    20.0
}
const fn default_s1() -> f32 {
    0.35
}
const fn default_clean_pits() -> bool {
    true
}
const fn default_duration() -> f32 {
    3600.0
}
const fn default_threshold() -> f32 {
    0.15
}

#[derive(Debug, Clone, Serialize)]
struct Ff1Snapshot {
    t_s: f32,
    peak_depth_m: f32,
    flooded_cells: usize,
    depth_2cm: Vec<u8>,
}

#[derive(Debug, Clone, Serialize)]
struct Ff1Output {
    cols: usize,
    rows: usize,
    dx_m: f32,
    steps: usize,
    wall_s: f64,
    peak_depth_m: f32,
    flooded_cells: usize,
    flooded_area_km2: f32,
    mass_in_m3: f64,
    mass_stored_m3: f64,
    mass_out_m3: f64,
    mass_drain_m3: f64,
    mass_residual_rel: f64,
    /// Peak depth per cell quantized in 2 cm increments (`0..255` -> `0.00..5.10 m`).
    depth_2cm: Vec<u8>,
    /// Final depth at `t = duration_s` quantized in 2 cm increments (`0..255` -> `0.00..5.10 m`).
    final_depth_2cm: Vec<u8>,
    final_peak_depth_m: f32,
    final_flooded_cells: usize,
    /// Optional time-series snapshots emitted every `snapshot_interval_s`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    snapshots: Vec<Ff1Snapshot>,
}

fn rain_field_at(stops: &[RainStop], t_s: f32) -> (f32, Option<[f32; 4]>) {
    let mut r_max = 0.0_f32;
    let mut best_corners: Option<[f32; 4]> = None;
    for s in stops {
        if t_s >= s.start_s && t_s < s.end_s {
            if let Some(c) = s.corner_rain_mm_hr {
                let c_clean = [c[0].max(0.0), c[1].max(0.0), c[2].max(0.0), c[3].max(0.0)];
                let cm = c_clean[0].max(c_clean[1]).max(c_clean[2]).max(c_clean[3]);
                if cm >= r_max {
                    r_max = cm;
                    best_corners = Some([
                        c_clean[0] * MM_HR_TO_M_S,
                        c_clean[1] * MM_HR_TO_M_S,
                        c_clean[2] * MM_HR_TO_M_S,
                        c_clean[3] * MM_HR_TO_M_S,
                    ]);
                }
            } else {
                let v = s.rain_mm_hr.max(0.0);
                if v > r_max {
                    r_max = v;
                    best_corners = None;
                }
            }
        }
    }
    (r_max * MM_HR_TO_M_S, best_corners)
}

fn tailwater_at(stops: &[TailwaterStop], t_s: f32) -> Option<f32> {
    let mut best: Option<f32> = None;
    for s in stops {
        if t_s >= s.start_s && t_s < s.end_s {
            best = Some(match best {
                Some(prev) => prev.max(s.stage_m),
                None => s.stage_m,
            });
        }
    }
    best
}

#[derive(Copy, Clone)]
struct HeapCell {
    elev: f32,
    idx: usize,
}
impl PartialEq for HeapCell {
    fn eq(&self, other: &Self) -> bool {
        self.elev.to_bits() == other.elev.to_bits() && self.idx == other.idx
    }
}
impl Eq for HeapCell {}
impl Ord for HeapCell {
    fn cmp(&self, other: &Self) -> Ordering {
        // Min-heap by elevation
        other
            .elev
            .total_cmp(&self.elev)
            .then_with(|| other.idx.cmp(&self.idx))
    }
}
impl PartialOrd for HeapCell {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

#[derive(Copy, Clone)]
struct BreachNode {
    cost: f32,
    steps: u16,
    idx: usize,
}
impl PartialEq for BreachNode {
    fn eq(&self, other: &Self) -> bool {
        self.cost.to_bits() == other.cost.to_bits() && self.idx == other.idx
    }
}
impl Eq for BreachNode {}
impl Ord for BreachNode {
    fn cmp(&self, other: &Self) -> Ordering {
        other
            .cost
            .total_cmp(&self.cost)
            .then_with(|| other.idx.cmp(&self.idx))
    }
}
impl PartialOrd for BreachNode {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// Lindsay (2016) channel-seeded least-cost breaching.
///
/// Carves road embankments, bridge decks, and DSM canopy spikes that artificially dam mapped
/// channels (`channel_mask > 0`) up to `max_len_m` (150 m off-channel, up to 240 m along channel)
/// and `max_depth_m` (1.5 m off-channel, 3.0 m on mapped channels) before Priority-Flood filling.
fn breach_channels_least_cost(
    z_in: &[f32],
    channel_mask: &[u8],
    cols: usize,
    rows: usize,
    dx_m: f32,
    max_len_m: f32,
    max_depth_m: f32,
) -> Vec<f32> {
    let n = cols * rows;
    let mut z = z_in.to_vec();
    let max_steps_land = (max_len_m / dx_m.max(1.0)).ceil().max(2.0) as u16;
    let max_steps_chan = ((max_len_m * 1.6) / dx_m.max(1.0)).ceil().max(3.0) as u16;
    let max_cut_chan = (max_depth_m * 4.0).max(6.0);

    // Collect channel pits (interior channel cells with no strictly lower 4-neighbor)
    let mut pits: Vec<(f32, usize)> = Vec::new();
    for r in 1..(rows.saturating_sub(1)) {
        for c in 1..(cols.saturating_sub(1)) {
            let idx = r * cols + c;
            if channel_mask[idx] == 0 {
                continue;
            }
            let zi = z[idx];
            let has_lower = z[idx - 1] < zi
                || z[idx + 1] < zi
                || z[idx - cols] < zi
                || z[idx + cols] < zi;
            if !has_lower {
                pits.push((zi, idx));
            }
        }
    }
    // Process lower downstream pits first so downstream blockages open before upstream pits search
    pits.sort_by(|a, b| a.0.total_cmp(&b.0));

    let mut best_cost = vec![f32::INFINITY; n];
    let mut parent = vec![usize::MAX; n];
    let mut touched: Vec<usize> = Vec::with_capacity(256);
    let mut heap: BinaryHeap<BreachNode> = BinaryHeap::with_capacity(256);

    for &(_, pit_idx) in &pits {
        let z_pit = z[pit_idx];
        // Re-check if already opened by a previous breach
        let r0 = pit_idx / cols;
        let c0 = pit_idx - r0 * cols;
        if r0 == 0 || r0 + 1 == rows || c0 == 0 || c0 + 1 == cols {
            continue;
        }
        if z[pit_idx - 1] < z_pit
            || z[pit_idx + 1] < z_pit
            || z[pit_idx - cols] < z_pit
            || z[pit_idx + cols] < z_pit
        {
            continue;
        }

        for &t in &touched {
            best_cost[t] = f32::INFINITY;
            parent[t] = usize::MAX;
        }
        touched.clear();
        heap.clear();

        best_cost[pit_idx] = 0.0;
        touched.push(pit_idx);
        heap.push(BreachNode {
            cost: 0.0,
            steps: 0,
            idx: pit_idx,
        });

        let mut target_idx: Option<usize> = None;
        while let Some(BreachNode { cost, steps, idx }) = heap.pop() {
            if cost > best_cost[idx] {
                continue;
            }
            let r = idx / cols;
            let c = idx - r * cols;
            let is_edge = r == 0 || r + 1 == rows || c == 0 || c + 1 == cols;
            if idx != pit_idx && (z[idx] < z_pit - 1e-4 || (is_edge && z[idx] <= z_pit)) {
                target_idx = Some(idx);
                break;
            }
            let limit_steps = if channel_mask[idx] > 0 {
                max_steps_chan
            } else {
                max_steps_land
            };
            if steps >= limit_steps {
                continue;
            }
            for (dr, dc) in [(-1_isize, 0_isize), (1, 0), (0, -1), (0, 1)] {
                let nr = r as isize + dr;
                let nc = c as isize + dc;
                if nr < 0 || nr >= rows as isize || nc < 0 || nc >= cols as isize {
                    continue;
                }
                let nidx = (nr as usize) * cols + (nc as usize);
                let cut = (z[nidx] - z_pit).max(0.0);
                let max_cut = if channel_mask[nidx] > 0 {
                    max_cut_chan
                } else {
                    max_depth_m
                };
                if cut > max_cut {
                    continue;
                }
                // Strongly prefer carving along mapped channel cells over crossing floodplain land
                let step_weight = if channel_mask[nidx] > 0 { 1.0_f32 } else { 4.0_f32 };
                let ncost = cost + step_weight * (cut + 0.02);
                if ncost < best_cost[nidx] {
                    if best_cost[nidx].is_infinite() {
                        touched.push(nidx);
                    }
                    best_cost[nidx] = ncost;
                    parent[nidx] = idx;
                    heap.push(BreachNode {
                        cost: ncost,
                        steps: steps + 1,
                        idx: nidx,
                    });
                }
            }
        }

        if let Some(tidx) = target_idx {
            // Backtrack breach path from target to pit and carve a monotonic linear ramp
            let mut path = Vec::new();
            let mut cur = tidx;
            while cur != usize::MAX {
                path.push(cur);
                if cur == pit_idx {
                    break;
                }
                cur = parent[cur];
            }
            path.reverse();
            if path.len() >= 2 {
                let z_start = z[pit_idx];
                let z_end = z[tidx].min(z_start - 1e-3);
                let denom = (path.len() - 1) as f32;
                for (k, &cell) in path.iter().enumerate().skip(1) {
                    let z_ramp = z_start + (z_end - z_start) * ((k as f32) / denom);
                    if z_ramp < z[cell] {
                        z[cell] = z_ramp;
                    }
                }
            }
        }
    }
    z
}

/// Barnes et al. (2014) Priority-Flood hydrological DEM conditioning with Lindsay (2016) channel
/// least-cost breaching for 30 m pluvial SWE.
///
/// Mapped channel cells (`channel_mask > 0`) are breached across embankments first and are NEVER
/// masked as closed ponds (`pond_mask = 1`).
fn condition_dem_priority_flood(
    z_in: &[f32],
    channel_mask: Option<&[u8]>,
    cols: usize,
    rows: usize,
    dx_m: f32,
    max_dep_m: f32,
) -> (Vec<f32>, Vec<u8>) {
    let n = cols * rows;
    let z_work = match channel_mask {
        Some(cm) if cm.len() == n => breach_channels_least_cost(z_in, cm, cols, rows, dx_m, 150.0, 1.5),
        _ => z_in.to_vec(),
    };
    let mut z_filled = vec![0.0_f32; n];
    let mut visited = vec![false; n];
    let mut heap = BinaryHeap::with_capacity(n / 2);

    for r in 0..rows {
        for c in 0..cols {
            if r == 0 || r + 1 == rows || c == 0 || c + 1 == cols {
                let idx = r * cols + c;
                visited[idx] = true;
                z_filled[idx] = z_work[idx];
                heap.push(HeapCell { elev: z_work[idx], idx });
            }
        }
    }

    const EPS: f32 = 1e-5;
    while let Some(HeapCell { elev, idx }) = heap.pop() {
        let r = idx / cols;
        let c = idx - r * cols;
        // Strict 4-connectivity matching the 4-face Bates (2010) SWE stencil so diagonal valleys
        // never remain unconditioned closed pits in 4-connected surface routing.
        for (dr, dc) in [(-1_isize, 0_isize), (1, 0), (0, -1), (0, 1)] {
            let nr = r as isize + dr;
            let nc = c as isize + dc;
            if nr < 0 || nr >= rows as isize || nc < 0 || nc >= cols as isize {
                continue;
            }
            let nidx = (nr as usize) * cols + (nc as usize);
            if visited[nidx] {
                continue;
            }
            visited[nidx] = true;
            let filled = z_work[nidx].max(elev + EPS);
            z_filled[nidx] = filled;
            heap.push(HeapCell { elev: filled, idx: nidx });
        }
    }

    let mut z_cond = Vec::with_capacity(n);
    let mut pond_mask = vec![0_u8; n];
    let inv_2dx = 1.0 / (2.0 * dx_m.max(1.0));
    for r in 0..rows {
        let rm = r.saturating_sub(1);
        let rp = (r + 1).min(rows - 1);
        for c in 0..cols {
            let cm = c.saturating_sub(1);
            let cp = (c + 1).min(cols - 1);
            let i = r * cols + c;
            let is_ch = channel_mask.map_or(false, |m| m.len() == n && m[i] > 0);
            if is_ch {
                // Mapped river/stream cells are never converted into closed ponds.
                // Breached channels already have z_filled == z_work; any unbreachable residual pit
                // is filled to its spill level so it never traps 10 m sinkholes or stalls CFL.
                z_cond.push(z_filled[i]);
                continue;
            }
            let dep = (z_filled[i] - z_work[i]).max(0.0);
            if dep > 1.2 {
                // Deep closed basin (> 1.2 m below spill): existing lake / retention pond / ex-mining quarry pit
                pond_mask[i] = 1;
                z_cond.push(z_filled[i]);
            } else if dep > 0.0 {
                let dz_dx_f = (z_filled[r * cols + cp] - z_filled[r * cols + cm]) * inv_2dx;
                let dz_dy_f = (z_filled[rp * cols + c] - z_filled[rm * cols + c]) * inv_2dx;
                let dz_dx_i = (z_work[r * cols + cp] - z_work[r * cols + cm]) * inv_2dx;
                let dz_dy_i = (z_work[rp * cols + c] - z_work[rm * cols + c]) * inv_2dx;
                let slope = (dz_dx_f * dz_dx_f + dz_dy_f * dz_dy_f)
                    .sqrt()
                    .max((dz_dx_i * dz_dx_i + dz_dy_i * dz_dy_i).sqrt());
                if slope > 0.025 {
                    // Rolling/hilly terrain (> 2.5% slope): fill closed micro-depressions so runoff routes
                    // downhill through unmapped <30 m culverts instead of speckling hillsides.
                    z_cond.push(z_filled[i]);
                } else if dep > max_dep_m {
                    // Flat urban/floodplain terrain: cap residual depression depth to max_dep_m
                    z_cond.push(z_filled[i] - max_dep_m);
                } else {
                    z_cond.push(z_work[i]);
                }
            } else {
                z_cond.push(z_work[i]);
            }
        }
    }
    (z_cond, pond_mask)
}

/// Exact Neal et al. (2012) dual storage-to-stage mapping for a sub-grid channel cell.
///
/// `h_eq = V_cell / (dx * dx)` is the cell-averaged water depth (m).
/// Returns `(eta_m, d_channel_m)`:
/// - In-bank (`h_eq <= h_bf_eq`): `d_c = h_eq / f_w`, `eta = z_bed + d_c`.
/// - Overbank (`h_eq > h_bf_eq`): `h_fp = h_eq - h_bf_eq`, `eta = z_bank + h_fp`, `d_c = (z_bank - z_bed) + h_fp`.
#[inline]
fn sgc_eta_and_depth(h_eq: f32, z_bed: f32, z_bank: f32, f_w: f32, h_bf_eq: f32) -> (f32, f32) {
    if f_w <= 0.0 {
        (z_bed + h_eq, h_eq)
    } else if h_eq <= h_bf_eq {
        let dc = h_eq / f_w;
        (z_bed + dc, dc)
    } else {
        let h_fp = h_eq - h_bf_eq;
        (z_bank + h_fp, (z_bank - z_bed) + h_fp)
    }
}

fn solve_bates_local_inertial(spec: &Ff1Spec) -> Result<Ff1Output, String> {
    let cols = spec.cols;
    let rows = spec.rows;
    let n = cols * rows;
    if cols < 3 || rows < 3 || spec.z_m.len() != n {
        return Err(format!(
            "invalid grid {}x{} for z_m len {}",
            cols,
            rows,
            spec.z_m.len()
        ));
    }
    if !(spec.dx_m.is_finite() && spec.dx_m > 0.0) {
        return Err("dx_m must be finite positive".to_owned());
    }

    let t_start = Instant::now();
    let dx = spec.dx_m;
    let inv_dx = 1.0_f32 / dx;
    let cell_area = (dx as f64) * (dx as f64);
    let s1 = spec.s1_saturation.clamp(0.0, 1.0);
    // Higher antecedent soil saturation S1 reduces effective loss capacity
    let s1_scale = 1.0 - 0.55 * s1;
    let mut drain_grid: Vec<f32> = match &spec.drain_mm_hr_grid {
        Some(g) if g.len() == n => g.iter().map(|&v| v.max(0.0) * MM_HR_TO_M_S).collect(),
        _ => vec![spec.drain_mm_hr.max(0.0) * s1_scale * MM_HR_TO_M_S; n],
    };
    let mut n2_grid: Vec<f32> = match &spec.manning_n_grid {
        Some(g) if g.len() == n => g.iter().map(|&v| { let nv = v.max(0.015); nv * nv }).collect(),
        _ => vec![spec.manning_n * spec.manning_n; n],
    };

    // Derive combined channel presence mask for DEM conditioning (channel_mask OR channel_width_m > 0)
    let derived_ch_mask: Option<Vec<u8>> = match (&spec.channel_mask, &spec.channel_width_m) {
        (Some(cm), Some(cw)) if cm.len() == n && cw.len() == n => {
            Some((0..n).map(|i| if cm[i] > 0 { cm[i] } else if cw[i] > 0.0 { 1 } else { 0 }).collect())
        }
        (Some(cm), _) if cm.len() == n => Some(cm.clone()),
        (None, Some(cw)) if cw.len() == n => Some(cw.iter().map(|&w| if w > 0.0 { 2 } else { 0 }).collect()),
        _ => None,
    };

    let (mut z_vec, mut pond_mask) = if spec.clean_isolated_pits {
        condition_dem_priority_flood(&spec.z_m, derived_ch_mask.as_deref(), cols, rows, dx, 0.10)
    } else {
        (spec.z_m.clone(), vec![0_u8; n])
    };
    if let Some(wm) = &spec.water_mask {
        if wm.len() == n {
            for i in 0..n {
                let is_ch = derived_ch_mask.as_deref().map_or(false, |cm| cm[i] > 0);
                // WorldCover-80 includes wide rivers; never mask mapped channels as closed ponds
                // or disable SGC conveyance across wide river cells.
                if wm[i] != 0 && !is_ch {
                    pond_mask[i] = 1;
                    drain_grid[i] = 0.0;
                }
            }
        }
    }

    // Sub-Grid Channel (SGC, Neal et al. 2012):
    // Per-cell sub-grid width w_c in (0, dx], fractional width f_w = w_c / dx, bed z_bed, bank z_bank,
    // bankfull equivalent cell depth h_bf_eq = f_w * (z_bank - z_bed), and channel Manning n_c^2.
    let mut z_bank = z_vec.clone();
    let mut ch_w = vec![0.0_f32; n];
    let mut ch_f = vec![0.0_f32; n];
    let mut h_bf_eq = vec![0.0_f32; n];
    let mut ch_n2 = vec![0.030_f32 * 0.030_f32; n];
    let mut is_channel = vec![false; n];
    if let Some(cm) = &derived_ch_mask {
        let z_orig = z_vec.clone();
        let opt_w = spec.channel_width_m.as_deref().filter(|v| v.len() == n);
        let opt_bed = spec.channel_bed_z_m.as_deref().filter(|v| v.len() == n);
        let opt_bank = spec.channel_bank_z_m.as_deref().filter(|v| v.len() == n);
        let opt_cn = spec.channel_manning_n.as_deref().filter(|v| v.len() == n);
        for r in 0..rows {
            for c in 0..cols {
                let i = r * cols + c;
                let cls = cm[i];
                if cls == 0 || pond_mask[i] != 0 {
                    continue;
                }
                let w_val = match opt_w {
                    Some(wv) => {
                        if wv[i] <= 0.0 {
                            continue;
                        }
                        wv[i].clamp(0.5, dx)
                    }
                    None => dx,
                };
                is_channel[i] = true;
                ch_w[i] = w_val;
                ch_f[i] = w_val * inv_dx;

                let (zb_i, zbk_i) = match (opt_bed, opt_bank) {
                    (Some(beds), Some(banks)) => {
                        let bank_lift = (banks[i] - spec.z_m[i]).clamp(0.0, 5.0);
                        let bk = if spec.clean_isolated_pits {
                            z_orig[i] + bank_lift
                        } else {
                            banks[i]
                        };
                        let bf = (banks[i] - beds[i]).clamp(0.4, 5.0);
                        let zb_raw = bk - bf;
                        let zb_safe = if spec.clean_isolated_pits {
                            zb_raw.min(z_orig[i] - 0.4)
                        } else {
                            zb_raw
                        };
                        (zb_safe, bk)
                    }
                    _ => {
                        // Derive bank crest from lowest adjacent non-channel land rim within +/-3 cells (90 m)
                        let r0 = r.saturating_sub(3);
                        let r1 = (r + 3).min(rows - 1);
                        let c0 = c.saturating_sub(3);
                        let c1 = (c + 3).min(cols - 1);
                        let mut bank_min = f32::INFINITY;
                        for rr in r0..=r1 {
                            let roff = rr * cols;
                            for cc in c0..=c1 {
                                let j = roff + cc;
                                if cm[j] == 0 && pond_mask[j] == 0 && z_orig[j] < bank_min {
                                    bank_min = z_orig[j];
                                }
                            }
                        }
                        let rim_elev = if bank_min.is_finite() {
                            z_orig[i].max(bank_min.min(z_orig[i] + 3.0))
                        } else {
                            z_orig[i]
                        };
                        let min_bf = if cls >= 2 { 1.8_f32 } else { 0.8_f32 };
                        let bf = (rim_elev - z_orig[i]).max(min_bf).min(4.0);
                        let bk = opt_bank.map_or(rim_elev, |banks| banks[i].max(z_orig[i]));
                        let b = opt_bed.map_or(bk - bf, |beds| beds[i].min(bk - 0.20));
                        (b, bk)
                    }
                };
                z_vec[i] = zb_i;
                z_bank[i] = zbk_i;
                h_bf_eq[i] = ch_f[i] * (zbk_i - zb_i).max(0.0);
                let nc = opt_cn.map_or(0.030_f32, |cn| cn[i].clamp(0.015, 0.15));
                ch_n2[i] = nc * nc;
                n2_grid[i] = n2_grid[i].min(0.045 * 0.045);
                drain_grid[i] = 0.0;
            }
        }
        // Smooth abrupt bankfull-depth transitions at cross-section joins so no vertical step walls form
        if spec.clean_isolated_pits {
            let mut bf_cur: Vec<f32> = (0..n)
                .map(|i| if is_channel[i] { (z_bank[i] - z_vec[i]).max(0.4) } else { 0.0 })
                .collect();
            let mut bf_next = bf_cur.clone();
            for _ in 0..3 {
                for r in 0..rows {
                    for c in 0..cols {
                        let i = r * cols + c;
                        if !is_channel[i] {
                            continue;
                        }
                        let mut sum = bf_cur[i] * 2.0;
                        let mut wsum = 2.0_f32;
                        for (dr, dc) in [(-1_isize, 0_isize), (1, 0), (0, -1), (0, 1)] {
                            let nr = r as isize + dr;
                            let nc = c as isize + dc;
                            if nr >= 0 && nr < rows as isize && nc >= 0 && nc < cols as isize {
                                let j = (nr as usize) * cols + (nc as usize);
                                if is_channel[j] {
                                    sum += bf_cur[j];
                                    wsum += 1.0;
                                }
                            }
                        }
                        bf_next[i] = (sum / wsum).clamp(0.4, 5.0);
                    }
                }
                std::mem::swap(&mut bf_cur, &mut bf_next);
            }
            for i in 0..n {
                if is_channel[i] {
                    z_vec[i] = z_bank[i] - bf_cur[i];
                    h_bf_eq[i] = ch_f[i] * bf_cur[i];
                }
            }
        }
    }

    // Mask open-sea & tidal lagoon cells (z <= 0.15 m connected to domain edge) out of land flood output;
    // coastal floodplains above 0.15 m MSL remain unmasked.
    if spec.mask_ocean {
        let mut queue = std::collections::VecDeque::new();
        let mut seen = vec![false; n];
        for r in 0..rows {
            for c in 0..cols {
                if r == 0 || r + 1 == rows || c == 0 || c + 1 == cols {
                    let idx = r * cols + c;
                    if spec.z_m[idx] <= 0.15 {
                        seen[idx] = true;
                        pond_mask[idx] = 1;
                        queue.push_back(idx);
                    }
                }
            }
        }
        while let Some(idx) = queue.pop_front() {
            let r = idx / cols;
            let c = idx - r * cols;
            for (dr, dc) in [(-1_isize, 0_isize), (1, 0), (0, -1), (0, 1)] {
                let nr = r as isize + dr;
                let nc = c as isize + dc;
                if nr < 0 || nr >= rows as isize || nc < 0 || nc >= cols as isize {
                    continue;
                }
                let nidx = (nr as usize) * cols + (nc as usize);
                if !seen[nidx] && spec.z_m[nidx] <= 0.15 {
                    seen[nidx] = true;
                    pond_mask[nidx] = 1;
                    queue.push_back(nidx);
                }
            }
        }
    }

    // Pre-compile ST1 sub-grid structures onto cell beds and face crest arrays
    let qx_stride = cols - 1;
    let mut levee_x = vec![-1.0e9_f32; rows * qx_stride];
    let mut levee_y = vec![-1.0e9_f32; (rows - 1) * cols];
    for st in &spec.structures {
        match st {
            HydraulicStructure::RetentionPond { cells, excavate_m } => {
                // Cap effective excavation to 0.6 m above base water level and mask interior storage
                // so detention ponds attenuate downstream runoff without stalling CFL or reading as street flood.
                let ex = excavate_m.clamp(0.0, 0.6);
                for &idx in cells {
                    if idx < n {
                        z_vec[idx] -= ex;
                        pond_mask[idx] = 1;
                    }
                }
            }
            HydraulicStructure::Levee { face_pairs, crest_z_m } => {
                for &(a, b) in face_pairs {
                    if a >= n || b >= n || a == b {
                        continue;
                    }
                    let (lo, hi) = if a < b { (a, b) } else { (b, a) };
                    let r_lo = lo / cols;
                    let c_lo = lo % cols;
                    let r_hi = hi / cols;
                    let c_hi = hi % cols;
                    if r_lo == r_hi && c_lo + 1 == c_hi {
                        let qi = r_lo * qx_stride + c_lo;
                        levee_x[qi] = levee_x[qi].max(*crest_z_m);
                    } else if c_lo == c_hi && r_lo + 1 == r_hi {
                        let qi = r_lo * cols + c_lo;
                        levee_y[qi] = levee_y[qi].max(*crest_z_m);
                    }
                }
            }
            _ => {}
        }
    }
    let z: &[f32] = &z_vec;

    let mut h = vec![0.0_f32; n];
    let mut eta_grid = z.to_vec();
    let mut h_max_cell = vec![0.0_f32; n];
    let mut row_wet = vec![false; rows];
    let mut prev_row_wet = vec![false; rows];
    let mut prev2_row_wet = vec![false; rows];
    let mut s1_decay_accum_s = 0.0_f32;
    // qx / qy: 2D floodplain unit discharges (m^2/s), double-buffered for Almeida (2012) theta-weighting
    let mut qx = vec![0.0_f32; rows * (cols - 1)];
    let mut qy = vec![0.0_f32; (rows - 1) * cols];
    let mut qx_prev = vec![0.0_f32; rows * (cols - 1)];
    let mut qy_prev = vec![0.0_f32; (rows - 1) * cols];
    // qc_x / qc_y: 1D Neal (2012) sub-grid channel discharges (m^3/s), double-buffered
    let mut qc_x = vec![0.0_f32; rows * (cols - 1)];
    let mut qc_y = vec![0.0_f32; (rows - 1) * cols];
    let mut qc_x_prev = vec![0.0_f32; rows * (cols - 1)];
    let mut qc_y_prev = vec![0.0_f32; (rows - 1) * cols];
    // qtot_x / qtot_y: combined cell-equivalent unit discharges (m^2/s) used in continuity
    let mut qtot_x = vec![0.0_f32; rows * (cols - 1)];
    let mut qtot_y = vec![0.0_f32; (rows - 1) * cols];

    let mut t = 0.0_f32;
    let mut steps = 0_usize;
    let mut mass_in_m3 = 0.0_f64;
    let mut mass_drain_m3 = 0.0_f64;
    let mut mass_out_m3 = 0.0_f64;

    // Almeida et al. (2012) local inertial stability: theta=0.80 stabilizes alpha=0.65
    // and eliminates odd-even checkerboard oscillations in deep, low-friction SGC rivers.
    const ALMEIDA_THETA: f32 = 0.80;
    const ALMEIDA_HALF_OMT: f32 = 0.5 * (1.0 - ALMEIDA_THETA);
    let cfl_alpha = 0.65_f32;
    let dt_max = 12.0_f32;
    let dt_dry_max = 60.0_f32;
    let dt_min = 0.05_f32;
    let snap_iv = spec.snapshot_interval_s.filter(|&s| s >= 60.0);
    let mut next_snap_t = snap_iv.unwrap_or(f32::INFINITY);
    let mut snapshots: Vec<Ff1Snapshot> = Vec::new();
    let mut s1_cell = vec![s1.clamp(0.05, 1.0); n];
    let s1_scale_init = (1.0 - 0.55 * s1).max(0.25);
    let inv_rows_m1 = 1.0_f32 / (rows.saturating_sub(1).max(1) as f32);
    let inv_cols_m1 = 1.0_f32 / (cols.saturating_sub(1).max(1) as f32);
    let use_par = n >= 40_000;

    while t < spec.duration_s {
        std::mem::swap(&mut prev2_row_wet, &mut prev_row_wet);
        std::mem::swap(&mut prev_row_wet, &mut row_wet);
        std::mem::swap(&mut qx_prev, &mut qx);
        std::mem::swap(&mut qc_x_prev, &mut qc_x);
        std::mem::swap(&mut qy_prev, &mut qy);
        std::mem::swap(&mut qc_y_prev, &mut qc_y);
        let h_peak: f32 = if use_par {
            eta_grid
                .par_chunks_mut(cols)
                .zip(row_wet.par_iter_mut())
                .enumerate()
                .map(|(r, (eta_row, rw))| {
                    let row_off = r * cols;
                    let mut hp = 0.0_f32;
                    let mut any_wet = false;
                    for c in 0..cols {
                        let i = row_off + c;
                        let hi = h[i];
                        if hi <= 0.0 {
                            eta_row[c] = z[i];
                            continue;
                        }
                        if hi >= H_DRY {
                            any_wet = true;
                        }
                        let (etai, h_cfl) = if is_channel[i] {
                            sgc_eta_and_depth(hi, z[i], z_bank[i], ch_f[i], h_bf_eq[i])
                        } else {
                            (z[i] + hi, hi)
                        };
                        eta_row[c] = etai;
                        if h_cfl > hp {
                            hp = h_cfl;
                        }
                    }
                    *rw = any_wet;
                    hp
                })
                .reduce(|| 0.0_f32, f32::max)
        } else {
            let mut hp = 0.0_f32;
            for r in 0..rows {
                let row_off = r * cols;
                let mut any_wet = false;
                for c in 0..cols {
                    let i = row_off + c;
                    let hi = h[i];
                    if hi <= 0.0 {
                        eta_grid[i] = z[i];
                        continue;
                    }
                    if hi >= H_DRY {
                        any_wet = true;
                    }
                    let (etai, h_cfl) = if is_channel[i] {
                        sgc_eta_and_depth(hi, z[i], z_bank[i], ch_f[i], h_bf_eq[i])
                    } else {
                        (z[i] + hi, hi)
                    };
                    eta_grid[i] = etai;
                    if h_cfl > hp {
                        hp = h_cfl;
                    }
                }
                row_wet[r] = any_wet;
            }
            hp
        };
        let (rain_m_s, rain_corners) = rain_field_at(&spec.stops, t);
        let tw_opt = tailwater_at(&spec.tailwater_stops, t);
        let has_inflow = spec.structures.iter().any(|st| match st {
            HydraulicStructure::Inflow { q_m3_s, start_s, end_s, .. } => *q_m3_s > 0.0 && t >= *start_s && t < *end_s,
            HydraulicStructure::OverbankWeir { length_m, start_s, end_s, .. } => *length_m > 0.0 && t >= *start_s && t < *end_s,
            _ => false,
        });
        let dt_cfl = if h_peak > 1e-3 {
            (cfl_alpha * dx / (G * h_peak).sqrt()).clamp(dt_min, dt_max)
        } else if rain_m_s == 0.0 && !has_inflow && tw_opt.is_none() {
            dt_dry_max
        } else {
            dt_max
        };
        let mut dt = dt_cfl;
        if t + dt > spec.duration_s {
            dt = (spec.duration_s - t).max(1e-4);
        }
        if let Some(_iv) = snap_iv {
            if t < next_snap_t && t + dt > next_snap_t {
                dt = (next_snap_t - t).max(1e-4);
            }
        }

        if spec.dynamic_s1 {
            s1_decay_accum_s += dt;
            if s1_decay_accum_s >= 300.0 {
                let batch_decay = (-0.15_f32 * (s1_decay_accum_s / 86400.0)).exp();
                for v in &mut s1_cell {
                    *v = (*v * batch_decay).max(0.05);
                }
                s1_decay_accum_s = 0.0;
            }
        }
        let rain_dh_uniform = rain_m_s * dt;

        // 1. Update interior x-face discharges (Almeida 2012 theta-stabilized + Neal 2012 SGC + ST1 levee crest)
        let qx_p: &[f32] = &qx_prev;
        let qcx_p: &[f32] = &qc_x_prev;
        let update_x_row = |r: usize, qx_r: &mut [f32], qcx_r: &mut [f32], qtx_r: &mut [f32]| {
            if !row_wet[r] {
                if prev_row_wet[r] || prev2_row_wet[r] {
                    qx_r.fill(0.0);
                    qcx_r.fill(0.0);
                    qtx_r.fill(0.0);
                }
                return;
            }
            let row_off = r * cols;
            let qrow_off = r * qx_stride;
            for c in 0..qx_stride {
                let il = row_off + c;
                let ir = il + 1;
                let hl = h[il];
                let hr = h[ir];
                if hl < H_DRY && hr < H_DRY {
                    qx_r[c] = 0.0;
                    qcx_r[c] = 0.0;
                    qtx_r[c] = 0.0;
                    continue;
                }
                let qi = qrow_off + c;
                let zl = z[il];
                let zr = z[ir];
                let etal = eta_grid[il];
                let etar = eta_grid[ir];
                let slope = (etar - etal) * inv_dx;

                if is_channel[il] && is_channel[ir] {
                    let wf = ch_w[il].min(ch_w[ir]);
                    let hc = etal.max(etar) - zl.max(zr);
                    let mut qc_new = if hc > H_DRY {
                        let area_c = wf * hc;
                        let qc_c = qcx_p[qi];
                        let qc_l = if c > 0 { qcx_p[qi - 1] } else { qc_c };
                        let qc_rr = if c + 1 < qx_stride { qcx_p[qi + 1] } else { qc_c };
                        let qc_star = ALMEIDA_THETA * qc_c + ALMEIDA_HALF_OMT * (qc_l + qc_rr);
                        let numer = qc_star - G * area_c * dt * slope;
                        if qc_star == 0.0 {
                            numer
                        } else {
                            let rh = area_c / (wf + 2.0 * hc);
                            let nc2 = 0.5 * (ch_n2[il] + ch_n2[ir]);
                            let denom = 1.0 + G * dt * nc2 * qc_star.abs() / (area_c * rh * rh.cbrt());
                            numer / denom
                        }
                    } else {
                        0.0
                    };
                    let fp_frac = ((dx - wf) * inv_dx).clamp(0.0, 1.0);
                    let z_bk_f = z_bank[il].max(z_bank[ir]).max(levee_x[qi]);
                    let h_fp = etal.max(etar) - z_bk_f;
                    let mut qfp_new = if fp_frac > 1e-4 && h_fp > H_DRY {
                        let q_c = qx_p[qi];
                        let q_l = if c > 0 { qx_p[qi - 1] } else { q_c };
                        let q_rr = if c + 1 < qx_stride { qx_p[qi + 1] } else { q_c };
                        let q_star = ALMEIDA_THETA * q_c + ALMEIDA_HALF_OMT * (q_l + q_rr);
                        let numer = q_star - G * h_fp * dt * slope;
                        if q_star == 0.0 {
                            numer
                        } else {
                            let n2_face = 0.5 * (n2_grid[il] + n2_grid[ir]);
                            let denom = 1.0 + G * dt * n2_face * q_star.abs() / (h_fp * h_fp * h_fp.cbrt());
                            numer / denom
                        }
                    } else {
                        0.0
                    };
                    let mut q_tot = qc_new * inv_dx + qfp_new * fp_frac;
                    let q_lim = 0.25 * dx * (if q_tot > 0.0 { hl } else { hr }) / dt;
                    if q_tot.abs() > q_lim && q_tot.abs() > 1e-12 {
                        let scale = q_lim / q_tot.abs();
                        qc_new *= scale;
                        qfp_new *= scale;
                        q_tot = q_lim.copysign(q_tot);
                    }
                    qcx_r[c] = qc_new;
                    qx_r[c] = qfp_new;
                    qtx_r[c] = q_tot;
                } else {
                    qcx_r[c] = 0.0;
                    let z_barrier = if is_channel[il] != is_channel[ir] {
                        let land_into_ch = (is_channel[ir] && etal > etar) || (is_channel[il] && etar > etal);
                        if land_into_ch {
                            let z_land = if is_channel[il] { zr } else { zl };
                            z_land.max(levee_x[qi])
                        } else {
                            z_bank[il].max(z_bank[ir]).max(levee_x[qi])
                        }
                    } else {
                        zl.max(zr).max(levee_x[qi])
                    };
                    let h_flow = etal.max(etar) - z_barrier;
                    if h_flow <= H_DRY {
                        qx_r[c] = 0.0;
                        qtx_r[c] = 0.0;
                        continue;
                    }
                    let q_c = qx_p[qi];
                    let q_l = if c > 0 { qx_p[qi - 1] } else { q_c };
                    let q_rr = if c + 1 < qx_stride { qx_p[qi + 1] } else { q_c };
                    let q_star = ALMEIDA_THETA * q_c + ALMEIDA_HALF_OMT * (q_l + q_rr);
                    let eff_slope = if is_channel[il] != is_channel[ir] {
                        (etar.max(z_barrier) - etal.max(z_barrier)) * inv_dx
                    } else {
                        slope
                    };
                    let numer = q_star - G * h_flow * dt * eff_slope;
                    let mut q_new = if q_star == 0.0 {
                        numer
                    } else {
                        let n2_face = 0.5 * (n2_grid[il] + n2_grid[ir]);
                        let denom = 1.0 + G * dt * n2_face * q_star.abs() / (h_flow * h_flow * h_flow.cbrt());
                        numer / denom
                    };
                    let q_lim = 0.25 * dx * (if q_new > 0.0 { hl } else { hr }) / dt;
                    if q_new.abs() > q_lim {
                        q_new = q_lim.copysign(q_new);
                    }
                    qx_r[c] = q_new;
                    qtx_r[c] = q_new;
                }
            }
        };
        if use_par {
            qx.par_chunks_mut(qx_stride)
                .zip(qc_x.par_chunks_mut(qx_stride))
                .zip(qtot_x.par_chunks_mut(qx_stride))
                .enumerate()
                .for_each(|(r, ((qx_r, qcx_r), qtx_r))| update_x_row(r, qx_r, qcx_r, qtx_r));
        } else {
            for (r, ((qx_r, qcx_r), qtx_r)) in qx
                .chunks_mut(qx_stride)
                .zip(qc_x.chunks_mut(qx_stride))
                .zip(qtot_x.chunks_mut(qx_stride))
                .enumerate()
            {
                update_x_row(r, qx_r, qcx_r, qtx_r);
            }
        }

        // 2. Update interior y-face discharges (Almeida 2012 theta-stabilized + Neal 2012 SGC + ST1 levee crest)
        let qy_p: &[f32] = &qy_prev;
        let qcy_p: &[f32] = &qc_y_prev;
        let y_rows = rows - 1;
        let update_y_row = |r: usize, qy_r: &mut [f32], qcy_r: &mut [f32], qty_r: &mut [f32]| {
            if !row_wet[r] && !row_wet[r + 1] {
                if prev_row_wet[r] || prev_row_wet[r + 1] || prev2_row_wet[r] || prev2_row_wet[r + 1] {
                    qy_r.fill(0.0);
                    qcy_r.fill(0.0);
                    qty_r.fill(0.0);
                }
                return;
            }
            let row_t = r * cols;
            let row_b = (r + 1) * cols;
            for c in 0..cols {
                let it = row_t + c;
                let ib = row_b + c;
                let ht = h[it];
                let hb = h[ib];
                if ht < H_DRY && hb < H_DRY {
                    qy_r[c] = 0.0;
                    qcy_r[c] = 0.0;
                    qty_r[c] = 0.0;
                    continue;
                }
                let qi = row_t + c;
                let zt = z[it];
                let zb = z[ib];
                let etat = eta_grid[it];
                let etab = eta_grid[ib];
                let slope = (etab - etat) * inv_dx;

                if is_channel[it] && is_channel[ib] {
                    let wf = ch_w[it].min(ch_w[ib]);
                    let hc = etat.max(etab) - zt.max(zb);
                    let mut qc_new = if hc > H_DRY {
                        let area_c = wf * hc;
                        let qc_c = qcy_p[qi];
                        let qc_u = if r > 0 { qcy_p[qi - cols] } else { qc_c };
                        let qc_d = if r + 1 < y_rows { qcy_p[qi + cols] } else { qc_c };
                        let qc_star = ALMEIDA_THETA * qc_c + ALMEIDA_HALF_OMT * (qc_u + qc_d);
                        let numer = qc_star - G * area_c * dt * slope;
                        if qc_star == 0.0 {
                            numer
                        } else {
                            let rh = area_c / (wf + 2.0 * hc);
                            let nc2 = 0.5 * (ch_n2[it] + ch_n2[ib]);
                            let denom = 1.0 + G * dt * nc2 * qc_star.abs() / (area_c * rh * rh.cbrt());
                            numer / denom
                        }
                    } else {
                        0.0
                    };
                    let fp_frac = ((dx - wf) * inv_dx).clamp(0.0, 1.0);
                    let z_bk_f = z_bank[it].max(z_bank[ib]).max(levee_y[qi]);
                    let h_fp = etat.max(etab) - z_bk_f;
                    let mut qfp_new = if fp_frac > 1e-4 && h_fp > H_DRY {
                        let q_c = qy_p[qi];
                        let q_u = if r > 0 { qy_p[qi - cols] } else { q_c };
                        let q_d = if r + 1 < y_rows { qy_p[qi + cols] } else { q_c };
                        let q_star = ALMEIDA_THETA * q_c + ALMEIDA_HALF_OMT * (q_u + q_d);
                        let numer = q_star - G * h_fp * dt * slope;
                        if q_star == 0.0 {
                            numer
                        } else {
                            let n2_face = 0.5 * (n2_grid[it] + n2_grid[ib]);
                            let denom = 1.0 + G * dt * n2_face * q_star.abs() / (h_fp * h_fp * h_fp.cbrt());
                            numer / denom
                        }
                    } else {
                        0.0
                    };
                    let mut q_tot = qc_new * inv_dx + qfp_new * fp_frac;
                    let q_lim = 0.25 * dx * (if q_tot > 0.0 { ht } else { hb }) / dt;
                    if q_tot.abs() > q_lim && q_tot.abs() > 1e-12 {
                        let scale = q_lim / q_tot.abs();
                        qc_new *= scale;
                        qfp_new *= scale;
                        q_tot = q_lim.copysign(q_tot);
                    }
                    qcy_r[c] = qc_new;
                    qy_r[c] = qfp_new;
                    qty_r[c] = q_tot;
                } else {
                    qcy_r[c] = 0.0;
                    let z_barrier = if is_channel[it] != is_channel[ib] {
                        let land_into_ch = (is_channel[ib] && etat > etab) || (is_channel[it] && etab > etat);
                        if land_into_ch {
                            let z_land = if is_channel[it] { zb } else { zt };
                            z_land.max(levee_y[qi])
                        } else {
                            z_bank[it].max(z_bank[ib]).max(levee_y[qi])
                        }
                    } else {
                        zt.max(zb).max(levee_y[qi])
                    };
                    let h_flow = etat.max(etab) - z_barrier;
                    if h_flow <= H_DRY {
                        qy_r[c] = 0.0;
                        qty_r[c] = 0.0;
                        continue;
                    }
                    let q_c = qy_p[qi];
                    let q_u = if r > 0 { qy_p[qi - cols] } else { q_c };
                    let q_d = if r + 1 < y_rows { qy_p[qi + cols] } else { q_c };
                    let q_star = ALMEIDA_THETA * q_c + ALMEIDA_HALF_OMT * (q_u + q_d);
                    let eff_slope = if is_channel[it] != is_channel[ib] {
                        (etab.max(z_barrier) - etat.max(z_barrier)) * inv_dx
                    } else {
                        slope
                    };
                    let numer = q_star - G * h_flow * dt * eff_slope;
                    let mut q_new = if q_star == 0.0 {
                        numer
                    } else {
                        let n2_face = 0.5 * (n2_grid[it] + n2_grid[ib]);
                        let denom = 1.0 + G * dt * n2_face * q_star.abs() / (h_flow * h_flow * h_flow.cbrt());
                        numer / denom
                    };
                    let q_lim = 0.25 * dx * (if q_new > 0.0 { ht } else { hb }) / dt;
                    if q_new.abs() > q_lim {
                        q_new = q_lim.copysign(q_new);
                    }
                    qy_r[c] = q_new;
                    qty_r[c] = q_new;
                }
            }
        };
        if use_par {
            qy.par_chunks_mut(cols)
                .zip(qc_y.par_chunks_mut(cols))
                .zip(qtot_y.par_chunks_mut(cols))
                .enumerate()
                .for_each(|(r, ((qy_r, qcy_r), qty_r))| update_y_row(r, qy_r, qcy_r, qty_r));
        } else {
            for (r, ((qy_r, qcy_r), qty_r)) in qy
                .chunks_mut(cols)
                .zip(qc_y.chunks_mut(cols))
                .zip(qtot_y.chunks_mut(cols))
                .enumerate()
            {
                update_y_row(r, qy_r, qcy_r, qty_r);
            }
        }

        // 3. Continuity update + rainfall + tailwater-gated drainage + perimeter boundary
        let dt_inv_dx = dt * inv_dx;

        // Outfall-linked drainage throttle: when a catchment flap-gate outfall is submerged by high tide/tailwater,
        // gravity storm drains across the connected low-lying basin (z <= tw + 4.0 m) lose discharge head.
        let mut outfall_drain_mult = 1.0_f32;
        if let Some(tw) = tw_opt {
            if let Some(inv_z) = spec.outfall_invert_z_m {
                if tw > inv_z + 0.15 {
                    let lock = ((tw - inv_z) / 1.2).clamp(0.0, 0.90);
                    outfall_drain_mult = outfall_drain_mult.min(1.0 - lock);
                }
            }
            for st in &spec.structures {
                if let HydraulicStructure::FlapGate { invert_z_m, forced_closed, .. } = *st {
                    if forced_closed {
                        outfall_drain_mult = outfall_drain_mult.min(0.10);
                    } else if tw > invert_z_m + 0.15 {
                        let lock = ((tw - invert_z_m) / 1.2).clamp(0.0, 0.90);
                        outfall_drain_mult = outfall_drain_mult.min(1.0 - lock);
                    }
                }
            }
        }

        let cont_row = |r: usize, h_row: &mut [f32], s1_row: &mut [f32]| -> (f64, f64, f64) {
            let is_tb_edge = r == 0 || r + 1 == rows;
            let row_dry_idle = rain_m_s == 0.0
                && !row_wet[r]
                && !(r > 0 && row_wet[r - 1])
                && !(r + 1 < rows && row_wet[r + 1]);
            if row_dry_idle && tw_opt.is_none() {
                return (0.0, 0.0, 0.0);
            }
            let row_off = r * cols;
            let qrow_off = r * qx_stride;
            let mut r_in = 0.0_f64;
            let mut r_drain = 0.0_f64;
            let mut r_out = 0.0_f64;
            let only_lr_edges = row_dry_idle && !is_tb_edge;
            let mut c = 0_usize;
            while c < cols {
                let idx = row_off + c;
                let qw = if c > 0 { qtot_x[qrow_off + c - 1] } else { 0.0 };
                let qe = if c + 1 < cols { qtot_x[qrow_off + c] } else { 0.0 };
                let qn = if r > 0 { qtot_y[(r - 1) * cols + c] } else { 0.0 };
                let qs = if r + 1 < rows { qtot_y[row_off + c] } else { 0.0 };
                let flux_sum = qw - qe + qn - qs;
                let h_old = h_row[c];
                if h_old == 0.0 && flux_sum == 0.0 && rain_m_s == 0.0 && tw_opt.is_none() {
                    c += 1;
                    continue;
                }

                let rain_dh = match rain_corners {
                    Some([nw, ne, sw, se]) => {
                        let u = (c as f32) * inv_cols_m1;
                        let v = (r as f32) * inv_rows_m1;
                        let top = nw + (ne - nw) * u;
                        let bot = sw + (se - sw) * u;
                        (top + (bot - top) * v) * dt
                    }
                    None => rain_dh_uniform,
                };
                let mut h_new = (h_old + dt_inv_dx * flux_sum + rain_dh).max(0.0);
                r_in += rain_dh as f64;

                if h_new > 0.0 {
                    let submergence_scale = match tw_opt {
                        Some(tw) => {
                            let local_s = ((z[idx] - tw) / 0.5).clamp(0.0, 1.0);
                            let basin_s = if z[idx] <= tw + 4.5 { outfall_drain_mult } else { 1.0 };
                            local_s.min(basin_s)
                        }
                        None => 1.0,
                    };
                    let s1_dyn_mult = if spec.dynamic_s1 {
                        (1.0 - 0.55 * s1_row[c]) / s1_scale_init
                    } else {
                        1.0
                    };
                    let drain_dh = drain_grid[idx] * s1_dyn_mult * submergence_scale * dt;
                    let et_deep_dh = if rain_dh == 0.0
                        && h_new > H_DRY
                        && spec.dynamic_s1
                        && !is_channel[idx]
                        && pond_mask[idx] == 0
                    {
                        0.6 * MM_HR_TO_M_S * dt * (h_new / (h_new + 0.05))
                    } else {
                        0.0
                    };
                    let total_loss_dh = drain_dh + et_deep_dh;
                    if total_loss_dh > 0.0 {
                        let removed = total_loss_dh.min(h_new);
                        h_new -= removed;
                        r_drain += removed as f64;
                        if spec.dynamic_s1 && removed > 0.0 {
                            s1_row[c] = (s1_row[c] + (removed * 1000.0) / 110.0).min(1.0);
                        }
                    }
                }

                if is_tb_edge || c == 0 || c + 1 == cols {
                    let (eta, d_eff) = sgc_eta_and_depth(h_new, z[idx], z_bank[idx], ch_f[idx], h_bf_eq[idx]);
                    let w_exit_frac = if is_channel[idx] { ch_f[idx] } else { 1.0 };
                    match tw_opt {
                        Some(tw) => {
                            // On real coastal tiles (mask_ocean=true), normal daily astronomical tide
                            // (<= local HAT crest) acts strictly as a downstream backwater/outfall-head
                            // boundary and only injects ocean surge when tailwater exceeds the local HAT crest.
                            let surge_crest = spec.coastal_surge_crest_m.unwrap_or(2.35);
                            let eff_crest = if spec.mask_ocean {
                                eta.max(surge_crest)
                            } else {
                                eta
                            };
                            if tw > eff_crest + H_DRY {
                                let dh_head = tw - eff_crest;
                                let q_in = (G * dh_head).sqrt() * dh_head * 0.35 * w_exit_frac;
                                let in_dh = (q_in * dt_inv_dx).min(dh_head * w_exit_frac * 0.5);
                                h_new += in_dh;
                                r_in += in_dh as f64;
                            } else if eta > tw + H_DRY && h_new > H_DRY {
                                let h_net = (eta - tw).min(d_eff);
                                let q_exit = if is_channel[idx] {
                                    let q_c_u = ch_f[idx] * (G * h_net).sqrt() * h_net * 0.35;
                                    let h_fp = (h_new - h_bf_eq[idx]).max(0.0);
                                    let h_fp_net = (eta - tw).min(h_fp);
                                    let q_fp_u = (1.0 - ch_f[idx]) * (G * h_fp_net).sqrt() * h_fp_net * 0.35;
                                    q_c_u + q_fp_u
                                } else {
                                    (G * h_net).sqrt() * h_net * 0.35
                                };
                                let out_dh = (q_exit * dt_inv_dx).min(h_new);
                                h_new -= out_dh;
                                r_out += out_dh as f64;
                            }
                        }
                        None => {
                            if h_new > H_DRY {
                                let q_exit = if is_channel[idx] {
                                    let q_c_u = ch_f[idx] * (G * d_eff).sqrt() * d_eff * 0.45;
                                    let h_fp = (h_new - h_bf_eq[idx]).max(0.0);
                                    let q_fp_u = (1.0 - ch_f[idx]) * (G * h_fp).sqrt() * h_fp * 0.35;
                                    q_c_u + q_fp_u
                                } else {
                                    (G * h_new).sqrt() * h_new * 0.35
                                };
                                let out_dh = (q_exit * dt_inv_dx).min(h_new);
                                h_new -= out_dh;
                                r_out += out_dh as f64;
                            }
                        }
                    }
                }

                if h_new < 0.0 {
                    h_new = 0.0;
                }
                h_row[c] = h_new;
                if only_lr_edges && c == 0 && cols > 1 {
                    c = cols - 1;
                } else {
                    c += 1;
                }
            }
            (r_in, r_drain, r_out)
        };
        let (mut step_in, step_drain, mut step_out) = if use_par {
            h.par_chunks_mut(cols)
                .zip(s1_cell.par_chunks_mut(cols))
                .enumerate()
                .map(|(r, (h_row, s1_row))| cont_row(r, h_row, s1_row))
                .reduce(|| (0.0, 0.0, 0.0), |a, b| (a.0 + b.0, a.1 + b.1, a.2 + b.2))
        } else {
            let mut acc = (0.0, 0.0, 0.0);
            for (r, (h_row, s1_row)) in h.chunks_mut(cols).zip(s1_cell.chunks_mut(cols)).enumerate() {
                let d = cont_row(r, h_row, s1_row);
                acc.0 += d.0;
                acc.1 += d.1;
                acc.2 += d.2;
            }
            acc
        };

        // 4. ST1 point & link structures (culverts, tidal flap-gates, pumps)
        if !spec.structures.is_empty() {
            let inv_area = 1.0_f32 / (dx * dx);
            for st in &spec.structures {
                match st {
                    &HydraulicStructure::Culvert {
                        cell_a,
                        cell_b,
                        invert_z_m,
                        width_m,
                        height_m,
                        discharge_coeff,
                    } => {
                        if cell_a >= n || cell_b >= n || cell_a == cell_b {
                            continue;
                        }
                        let (eta_a, _) = sgc_eta_and_depth(h[cell_a], z[cell_a], z_bank[cell_a], ch_f[cell_a], h_bf_eq[cell_a]);
                        let (eta_b, _) = sgc_eta_and_depth(h[cell_b], z[cell_b], z_bank[cell_b], ch_f[cell_b], h_bf_eq[cell_b]);
                        let max_eta = eta_a.max(eta_b);
                        if max_eta <= invert_z_m + H_DRY {
                            continue;
                        }
                        let dh_head = (eta_a - eta_b).abs();
                        if dh_head <= H_DRY {
                            continue;
                        }
                        let flow_depth = (max_eta - invert_z_m).min(height_m.max(0.1));
                        let area_open = width_m.max(0.1) * flow_depth;
                        let q_m3_s = discharge_coeff.clamp(0.1, 0.95) * area_open * (2.0 * G * dh_head).sqrt();
                        let dh_req = q_m3_s * dt * inv_area;
                        let stor_a = if is_channel[cell_a] && h[cell_a] < h_bf_eq[cell_a] { ch_f[cell_a] } else { 1.0 };
                        let stor_b = if is_channel[cell_b] && h[cell_b] < h_bf_eq[cell_b] { ch_f[cell_b] } else { 1.0 };
                        let head_cap = 0.5 * dh_head * stor_a.min(stor_b);
                        if eta_a > eta_b {
                            let dh_xfer = dh_req.min(0.25 * h[cell_a]).min(head_cap);
                            h[cell_a] -= dh_xfer;
                            h[cell_b] += dh_xfer;
                        } else {
                            let dh_xfer = dh_req.min(0.25 * h[cell_b]).min(head_cap);
                            h[cell_b] -= dh_xfer;
                            h[cell_a] += dh_xfer;
                        }
                    }
                    &HydraulicStructure::FlapGate {
                        cell,
                        invert_z_m,
                        width_m,
                        forced_closed,
                    } => {
                        if forced_closed || cell >= n || h[cell] <= H_DRY {
                            continue;
                        }
                        let (eta, d_eff) = sgc_eta_and_depth(h[cell], z[cell], z_bank[cell], ch_f[cell], h_bf_eq[cell]);
                        let outside = tw_opt.unwrap_or(invert_z_m).max(invert_z_m);
                        if eta > outside + H_DRY {
                            let dh_head = (eta - outside).min(d_eff);
                            let q_m3_s = 0.60 * width_m.max(0.2) * dh_head * (2.0 * G * dh_head).sqrt();
                            let stor_c = if is_channel[cell] && h[cell] < h_bf_eq[cell] { ch_f[cell] } else { 1.0 };
                            let out_dh = (q_m3_s * dt * inv_area).min(0.5 * dh_head * stor_c).min(h[cell]);
                            h[cell] -= out_dh;
                            step_out += out_dh as f64;
                        }
                    }
                    &HydraulicStructure::Pump {
                        cell,
                        capacity_m3_s,
                        on_depth_m,
                        offline,
                    } => {
                        if offline || cell >= n || h[cell] < on_depth_m {
                            continue;
                        }
                        let avail = (h[cell] - 0.02).max(0.0);
                        let out_dh = (capacity_m3_s.max(0.0) * dt * inv_area).min(avail);
                        if out_dh > 0.0 {
                            h[cell] -= out_dh;
                            step_out += out_dh as f64;
                        }
                    }
                    HydraulicStructure::Inflow {
                        cells,
                        q_m3_s,
                        start_s,
                        end_s,
                    } => {
                        let q_m3_s = *q_m3_s;
                        let start_s = *start_s;
                        let end_s = *end_s;
                        if q_m3_s <= 0.0 || cells.is_empty() || t < start_s || t >= end_s {
                            continue;
                        }
                        let valid_cnt = cells.iter().filter(|&&idx| idx < n).count();
                        if valid_cnt == 0 {
                            continue;
                        }
                        let dh_each = (q_m3_s * dt * inv_area) / (valid_cnt as f32);
                        for &idx in cells {
                            if idx < n {
                                h[idx] += dh_each;
                                step_in += dh_each as f64;
                            }
                        }
                    }
                    HydraulicStructure::OverbankWeir {
                        cells,
                        river_wse_m,
                        crest_z_m,
                        length_m,
                        start_s,
                        end_s,
                    } => {
                        let river_wse_m = *river_wse_m;
                        let crest_z_m = *crest_z_m;
                        let length_m = *length_m;
                        let start_s = *start_s;
                        let end_s = *end_s;
                        if length_m <= 0.0 || cells.is_empty() || t < start_s || t >= end_s {
                            continue;
                        }
                        let valid_cnt = cells.iter().filter(|&&idx| idx < n).count();
                        if valid_cnt == 0 {
                            continue;
                        }
                        let len_each = length_m / (valid_cnt as f32);
                        for &idx in cells {
                            if idx >= n {
                                continue;
                            }
                            let (eta_2d, _) = sgc_eta_and_depth(h[idx], z[idx], z_bank[idx], ch_f[idx], h_bf_eq[idx]);
                            let eff_crest = crest_z_m.max(z_bank[idx]);
                            let h_up = (river_wse_m.max(eta_2d) - eff_crest).max(0.0);
                            if h_up <= H_DRY {
                                continue;
                            }
                            let h_dn = (river_wse_m.min(eta_2d) - eff_crest).max(0.0);
                            let sub_ratio = (h_dn / h_up).clamp(0.0, 1.0);
                            // Villemonte (1947) submergence factor for broad-crested weir
                            let sub_fac = (1.0 - sub_ratio.powf(1.5)).max(0.0).powf(0.385);
                            let q_weir = 1.70 * len_each * h_up.powf(1.5) * sub_fac;
                            let head_diff = (river_wse_m - eta_2d).abs();
                            let stor_i = if is_channel[idx] && h[idx] < h_bf_eq[idx] { ch_f[idx] } else { 1.0 };
                            let dh = (q_weir * dt * inv_area).min(0.5 * head_diff * stor_i);
                            if river_wse_m > eta_2d {
                                h[idx] += dh;
                                step_in += dh as f64;
                            } else {
                                let out_dh = dh.min(h[idx]);
                                h[idx] -= out_dh;
                                step_out += out_dh as f64;
                            }
                        }
                    }
                    _ => {}
                }
            }
        }

        for i in 0..n {
            if h[i] > h_max_cell[i] {
                h_max_cell[i] = h[i];
            }
        }

        mass_in_m3 += step_in * cell_area;
        mass_drain_m3 += step_drain * cell_area;
        mass_out_m3 += step_out * cell_area;
        t += dt;
        steps += 1;

        if let Some(iv) = snap_iv {
            if t + 1e-3 >= next_snap_t {
                let mut sp_peak = 0.0_f32;
                let mut sp_cnt = 0_usize;
                let mut sp_q = Vec::with_capacity(n);
                for i in 0..n {
                    let df = if pond_mask[i] != 0 {
                        0.0
                    } else {
                        (h[i] - h_bf_eq[i]).max(0.0)
                    };
                    if df > sp_peak {
                        sp_peak = df;
                    }
                    if df >= spec.threshold_m {
                        sp_cnt += 1;
                    }
                    sp_q.push(((df * 50.0).round().clamp(0.0, 255.0)) as u8);
                }
                snapshots.push(Ff1Snapshot {
                    t_s: next_snap_t,
                    peak_depth_m: sp_peak,
                    flooded_cells: sp_cnt,
                    depth_2cm: sp_q,
                });
                next_snap_t += iv;
            }
        }
    }

    let mut peak_depth_m = 0.0_f32;
    let mut flooded_cells = 0_usize;
    let mut final_peak_depth_m = 0.0_f32;
    let mut final_flooded_cells = 0_usize;
    let mut mass_stored_m3 = 0.0_f64;
    let mut depth_2cm = Vec::with_capacity(n);
    let mut final_depth_2cm = Vec::with_capacity(n);

    for i in 0..n {
        mass_stored_m3 += (h[i] as f64) * cell_area;
        let d = if pond_mask[i] != 0 {
            0.0
        } else {
            (h_max_cell[i] - h_bf_eq[i]).max(0.0)
        };
        let df = if pond_mask[i] != 0 {
            0.0
        } else {
            (h[i] - h_bf_eq[i]).max(0.0)
        };
        if d > peak_depth_m {
            peak_depth_m = d;
        }
        if d >= spec.threshold_m {
            flooded_cells += 1;
        }
        if df > final_peak_depth_m {
            final_peak_depth_m = df;
        }
        if df >= spec.threshold_m {
            final_flooded_cells += 1;
        }
        depth_2cm.push(((d * 50.0).round().clamp(0.0, 255.0)) as u8);
        final_depth_2cm.push(((df * 50.0).round().clamp(0.0, 255.0)) as u8);
    }

    let mass_balance_err = (mass_in_m3 - (mass_stored_m3 + mass_drain_m3 + mass_out_m3)).abs();
    let mass_residual_rel = mass_balance_err / mass_in_m3.max(1.0);

    Ok(Ff1Output {
        cols,
        rows,
        dx_m: dx,
        steps,
        wall_s: t_start.elapsed().as_secs_f64(),
        peak_depth_m,
        flooded_cells,
        flooded_area_km2: ((flooded_cells as f64 * cell_area) / 1e6) as f32,
        mass_in_m3,
        mass_stored_m3,
        mass_out_m3,
        mass_drain_m3,
        mass_residual_rel,
        depth_2cm,
        final_depth_2cm,
        final_peak_depth_m,
        final_flooded_cells,
        snapshots,
    })
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.len() != 2 {
        eprintln!("Usage: ff1_pluvial_2d <spec.json> <out.json>");
        return ExitCode::FAILURE;
    }
    let spec_path = PathBuf::from(&args[0]);
    let out_path = PathBuf::from(&args[1]);
    let raw = match fs::read_to_string(&spec_path) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("read {} failed: {e}", spec_path.display());
            return ExitCode::FAILURE;
        }
    };
    let spec: Ff1Spec = match serde_json::from_str(&raw) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("parse {} failed: {e}", spec_path.display());
            return ExitCode::FAILURE;
        }
    };
    match solve_bates_local_inertial(&spec) {
        Ok(out) => {
            if let Err(e) = fs::write(&out_path, serde_json::to_string(&out).unwrap()) {
                eprintln!("write {} failed: {e}", out_path.display());
                return ExitCode::FAILURE;
            }
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("solve failed: {e}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_flat_walled_bowl_exact_mass_conservation() {
        // Closed bowl (high rim, flat interior): 60 mm/hr for 1 hr with 0 drain -> exact mass conserved
        let cols = 24;
        let rows = 24;
        let mut z = vec![0.0_f32; cols * rows];
        for r in 0..rows {
            for c in 0..cols {
                let d_edge = r.min(rows - 1 - r).min(c).min(cols - 1 - c);
                if d_edge <= 1 {
                    z[r * cols + c] = 5.0; // high rim prevents outflow
                } else {
                    let dr = (r as f32 - 11.5).abs();
                    let dc = (c as f32 - 11.5).abs();
                    z[r * cols + c] = 0.02 * (dr * dr + dc * dc);
                }
            }
        }
        let spec = Ff1Spec {
            cols,
            rows,
            dx_m: 30.0,
            manning_n: 0.035,
            drain_mm_hr: 0.0,
            s1_saturation: 0.0,
            drain_mm_hr_grid: None,
            manning_n_grid: None,
            water_mask: None,
            channel_mask: None,
            channel_width_m: None,
            channel_bed_z_m: None,
            channel_bank_z_m: None,
            channel_manning_n: None,
            duration_s: 1800.0,
            threshold_m: 0.10,
            clean_isolated_pits: false,
            tailwater_stops: vec![],
            structures: vec![],
            snapshot_interval_s: None,
            outfall_invert_z_m: None,
            dynamic_s1: false,
            mask_ocean: false,
            coastal_surge_crest_m: None,
            z_m: z,
            stops: vec![RainStop {
                start_s: 0.0,
                end_s: 900.0,
                rain_mm_hr: 80.0,
                corner_rain_mm_hr: None,
            }],
        };
        let out = solve_bates_local_inertial(&spec).unwrap();
        assert!(
            out.mass_residual_rel < 1e-4,
            "mass residual too high: {}",
            out.mass_residual_rel
        );
        // Bowl concentrates rain into center (> 20 mm uniform rain -> > 15 cm ponding at center)
        assert!(
            out.peak_depth_m > 0.15,
            "expected bowl ponding > 0.15 m, got {}",
            out.peak_depth_m
        );
    }

    #[test]
    fn test_drainage_capacity_suppresses_light_rain() {
        let cols = 16;
        let rows = 16;
        let spec = Ff1Spec {
            cols,
            rows,
            dx_m: 30.0,
            manning_n: 0.035,
            drain_mm_hr: 25.0,
            s1_saturation: 0.0,
            drain_mm_hr_grid: None,
            manning_n_grid: None,
            water_mask: None,
            channel_mask: None,
            channel_width_m: None,
            channel_bed_z_m: None,
            channel_bank_z_m: None,
            channel_manning_n: None,
            duration_s: 1200.0,
            threshold_m: 0.15,
            clean_isolated_pits: true,
            tailwater_stops: vec![],
            structures: vec![],
            snapshot_interval_s: None,
            outfall_invert_z_m: None,
            dynamic_s1: false,
            mask_ocean: false,
            coastal_surge_crest_m: None,
            z_m: vec![10.0; cols * rows],
            stops: vec![RainStop {
                start_s: 0.0,
                end_s: 1200.0,
                rain_mm_hr: 15.0,
                corner_rain_mm_hr: None,
            }],
        };
        let out = solve_bates_local_inertial(&spec).unwrap();
        assert!(out.peak_depth_m < 1e-4, "light rain below drain should stay dry");
        assert_eq!(out.flooded_cells, 0);
    }

    #[test]
    fn test_s1_saturation_increases_runoff_depth() {
        let mk = |s1: f32| Ff1Spec {
            cols: 16,
            rows: 16,
            dx_m: 30.0,
            manning_n: 0.035,
            drain_mm_hr: 30.0,
            s1_saturation: s1,
            drain_mm_hr_grid: None,
            manning_n_grid: None,
            water_mask: None,
            channel_mask: None,
            channel_width_m: None,
            channel_bed_z_m: None,
            channel_bank_z_m: None,
            channel_manning_n: None,
            duration_s: 1800.0,
            threshold_m: 0.01,
            clean_isolated_pits: true,
            tailwater_stops: vec![],
            structures: vec![],
            snapshot_interval_s: None,
            outfall_invert_z_m: None,
            dynamic_s1: false,
            mask_ocean: false,
            coastal_surge_crest_m: None,
            z_m: vec![10.0; 256],
            stops: vec![RainStop {
                start_s: 0.0,
                end_s: 1800.0,
                rain_mm_hr: 50.0,
                corner_rain_mm_hr: None,
            }],
        };
        let dry = solve_bates_local_inertial(&mk(0.1)).unwrap();
        let wet = solve_bates_local_inertial(&mk(0.9)).unwrap();
        assert!(
            wet.peak_depth_m > dry.peak_depth_m * 1.4,
            "saturated S1 ({}) must exceed dry S1 ({})",
            wet.peak_depth_m,
            dry.peak_depth_m
        );
    }

    #[test]
    fn test_priority_flood_masks_deep_quarry_preserves_street_depression() {
        let cols = 16;
        let rows = 16;
        let mut z = vec![10.0_f32; cols * rows];
        // Deep 5 m quarry pit (2x2 cells) -> should be masked as existing pond
        for r in 4..6 {
            for c in 4..6 {
                z[r * cols + c] = 5.0;
            }
        }
        // Shallow 0.40 m street depression (2x2 cells) -> should be preserved verbatim
        for r in 10..12 {
            for c in 10..12 {
                z[r * cols + c] = 9.60;
            }
        }
        let (zc, pm) = condition_dem_priority_flood(&z, None, cols, rows, 30.0, 0.60);
        assert_eq!(pm[4 * cols + 4], 1, "deep quarry must be masked as pond");
        assert!(zc[4 * cols + 4] >= 10.0, "deep quarry filled to spill level");
        assert_eq!(pm[10 * cols + 10], 0, "shallow street depression must not be masked");
        assert!((zc[10 * cols + 10] - 9.60).abs() < 1e-4, "shallow depression preserved verbatim");
    }

    #[test]
    fn test_tailwater_locks_drainage_and_drives_backwater_with_zero_rain() {
        let cols = 16;
        let rows = 16;
        let spec = Ff1Spec {
            cols,
            rows,
            dx_m: 30.0,
            manning_n: 0.035,
            drain_mm_hr: 30.0,
            s1_saturation: 0.8,
            drain_mm_hr_grid: None,
            manning_n_grid: None,
            water_mask: None,
            channel_mask: None,
            channel_width_m: None,
            channel_bed_z_m: None,
            channel_bank_z_m: None,
            channel_manning_n: None,
            duration_s: 3600.0,
            threshold_m: 0.15,
            clean_isolated_pits: false,
            tailwater_stops: vec![TailwaterStop {
                start_s: 0.0,
                end_s: 3600.0,
                stage_m: 2.0,
            }],
            structures: vec![],
            snapshot_interval_s: None,
            outfall_invert_z_m: None,
            dynamic_s1: false,
            mask_ocean: false,
            coastal_surge_crest_m: None,
            z_m: vec![1.4; cols * rows],
            stops: vec![], // Zero rain!
        };
        let out = solve_bates_local_inertial(&spec).unwrap();
        assert!(out.mass_residual_rel < 1e-4, "mass residual {}", out.mass_residual_rel);
        assert!(out.final_peak_depth_m > 0.45, "high tide must push backwater > 0.45 m, got {}", out.final_peak_depth_m);
        assert!(out.mass_drain_m3 < 1e-3, "gravity drainage must lock when z <= tailwater");
    }

    #[test]
    fn test_st1_levee_blocks_flood_until_overtopped() {
        let cols = 12;
        let rows = 12;
        let mut z = vec![2.0_f32; cols * rows];
        // Wet left half higher slope pushing toward right half
        for r in 0..rows {
            for c in 0..6 {
                z[r * cols + c] = 2.0;
            }
            for c in 6..cols {
                z[r * cols + c] = 1.5;
            }
        }
        let face_pairs: Vec<(usize, usize)> = (0..rows).map(|r| (r * cols + 5, r * cols + 6)).collect();
        let spec = Ff1Spec {
            cols,
            rows,
            dx_m: 30.0,
            manning_n: 0.035,
            drain_mm_hr: 0.0,
            s1_saturation: 1.0,
            drain_mm_hr_grid: None,
            manning_n_grid: None,
            water_mask: None,
            channel_mask: None,
            channel_width_m: None,
            channel_bed_z_m: None,
            channel_bank_z_m: None,
            channel_manning_n: None,
            duration_s: 1200.0,
            threshold_m: 0.05,
            clean_isolated_pits: false,
            tailwater_stops: vec![TailwaterStop { start_s: 0.0, end_s: 1200.0, stage_m: 2.4 }],
            structures: vec![HydraulicStructure::Levee { face_pairs, crest_z_m: 4.0 }],
            snapshot_interval_s: None,
            outfall_invert_z_m: None,
            dynamic_s1: false,
            mask_ocean: false,
            coastal_surge_crest_m: None,
            z_m: z,
            stops: vec![],
        };
        // Only test interior levee barrier on a closed-right domain: build a 3-sided levee box around (6,8)
        let mut box_pairs = Vec::new();
        for r in 4..8 {
            box_pairs.push((r * cols + 4, r * cols + 5));
            box_pairs.push((r * cols + 7, r * cols + 8));
        }
        for c in 5..8 {
            box_pairs.push((3 * cols + c, 4 * cols + c));
            box_pairs.push((7 * cols + c, 8 * cols + c));
        }
        let spec_box = Ff1Spec {
            structures: vec![HydraulicStructure::Levee { face_pairs: box_pairs, crest_z_m: 4.0 }],
            ..spec
        };
        let out = solve_bates_local_inertial(&spec_box).unwrap();
        assert!(out.mass_residual_rel < 1e-4, "mass residual {}", out.mass_residual_rel);
        // Cell (5, 6) inside the 4.0 m levee ring must stay completely dry despite 2.4 m external tide
        assert_eq!(out.depth_2cm[5 * cols + 6], 0, "levee-protected interior cell must stay dry");
        // Exterior cell (1, 1) must be wet from 2.4 m tide
        assert!(out.depth_2cm[1 * cols + 1] > 10, "exterior cell must flood");
    }

    #[test]
    fn test_st1_culvert_bypasses_embankment_mass_conserving() {
        let cols = 12;
        let rows = 8;
        let mut z = vec![2.0_f32; cols * rows];
        for r in 0..rows {
            // High rim around domain
            z[r * cols] = 6.0;
            z[r * cols + cols - 1] = 6.0;
            // High road embankment at col 6
            z[r * cols + 6] = 6.0;
            // Lower basin on right of embankment
            for c in 7..(cols - 1) {
                z[r * cols + c] = 1.0;
            }
        }
        for c in 0..cols {
            z[c] = 6.0;
            z[(rows - 1) * cols + c] = 6.0;
        }
        let spec = Ff1Spec {
            cols,
            rows,
            dx_m: 30.0,
            manning_n: 0.035,
            drain_mm_hr: 0.0,
            s1_saturation: 1.0,
            drain_mm_hr_grid: None,
            manning_n_grid: None,
            water_mask: None,
            channel_mask: None,
            channel_width_m: None,
            channel_bed_z_m: None,
            channel_bank_z_m: None,
            channel_manning_n: None,
            duration_s: 1200.0,
            threshold_m: 0.05,
            clean_isolated_pits: false,
            tailwater_stops: vec![],
            structures: vec![HydraulicStructure::Culvert {
                cell_a: 4 * cols + 5,
                cell_b: 4 * cols + 7,
                invert_z_m: 1.5,
                width_m: 4.0,
                height_m: 2.0,
                discharge_coeff: 0.65,
            }],
            snapshot_interval_s: None,
            outfall_invert_z_m: None,
            dynamic_s1: false,
            mask_ocean: false,
            coastal_surge_crest_m: None,
            z_m: z,
            stops: vec![RainStop { start_s: 0.0, end_s: 600.0, rain_mm_hr: 100.0, corner_rain_mm_hr: None }],
        };
        let out = solve_bates_local_inertial(&spec).unwrap();
        assert!(out.mass_residual_rel < 1e-4, "culvert must conserve mass: {}", out.mass_residual_rel);
        // Right side receives water both from rain and through culvert from higher left side
        assert!(out.final_depth_2cm[4 * cols + 7] > out.final_depth_2cm[4 * cols + 5]);
    }

    #[test]
    fn test_st1_flap_gate_locks_at_high_tide_and_pump_draws_down() {
        let cols = 10;
        let rows = 10;
        let mut z = vec![1.0_f32; cols * rows];
        for r in 0..rows {
            for c in 0..cols {
                if r == 0 || r + 1 == rows || c == 0 || c + 1 == cols {
                    z[r * cols + c] = 5.0; // walled polder
                }
            }
        }
        let mk = |tw: f32, pump_offline: bool| Ff1Spec {
            cols,
            rows,
            dx_m: 30.0,
            manning_n: 0.035,
            drain_mm_hr: 0.0,
            s1_saturation: 1.0,
            drain_mm_hr_grid: None,
            manning_n_grid: None,
            water_mask: None,
            channel_mask: None,
            channel_width_m: None,
            channel_bed_z_m: None,
            channel_bank_z_m: None,
            channel_manning_n: None,
            duration_s: 1800.0,
            threshold_m: 0.05,
            clean_isolated_pits: false,
            tailwater_stops: vec![TailwaterStop { start_s: 0.0, end_s: 1800.0, stage_m: tw }],
            structures: vec![
                HydraulicStructure::FlapGate { cell: 5 * cols + 5, invert_z_m: 0.5, width_m: 5.0, forced_closed: false },
                HydraulicStructure::Pump { cell: 4 * cols + 4, capacity_m3_s: 6.0, on_depth_m: 0.05, offline: pump_offline },
            ],
            snapshot_interval_s: None,
            outfall_invert_z_m: None,
            dynamic_s1: false,
            mask_ocean: false,
            coastal_surge_crest_m: None,
            z_m: z.clone(),
            stops: vec![RainStop { start_s: 0.0, end_s: 900.0, rain_mm_hr: 300.0, corner_rain_mm_hr: None }],
        };
        let low_tide_no_pump = solve_bates_local_inertial(&mk(0.2, true)).unwrap();
        let high_tide_no_pump = solve_bates_local_inertial(&mk(3.0, true)).unwrap();
        let high_tide_with_pump = solve_bates_local_inertial(&mk(3.0, false)).unwrap();

        assert!(
            low_tide_no_pump.mass_out_m3 > high_tide_no_pump.mass_out_m3 + 80.0,
            "low tide must drain through flap-gate (low={} vs high={} m3)",
            low_tide_no_pump.mass_out_m3,
            high_tide_no_pump.mass_out_m3
        );
        assert!(
            high_tide_no_pump.mass_stored_m3 > low_tide_no_pump.mass_stored_m3,
            "high tide must trap more water than low tide"
        );
        assert!(
            high_tide_with_pump.mass_stored_m3 < high_tide_no_pump.mass_stored_m3 * 0.9,
            "active pump must draw down trapped water during high tide ({} vs {})",
            high_tide_with_pump.mass_stored_m3,
            high_tide_no_pump.mass_stored_m3
        );
    }

    #[test]
    fn test_st1_inflow_and_outfall_linked_drainage_lock() {
        let cols = 12;
        let rows = 12;
        // Urban plain at z = 3.5 m (above 1.8 m tide, but connected to a coastal outfall at invert = 0.4 m)
        let z = vec![3.5_f32; cols * rows];
        let spec = Ff1Spec {
            cols,
            rows,
            dx_m: 30.0,
            manning_n: 0.035,
            drain_mm_hr: 25.0,
            s1_saturation: 0.6,
            drain_mm_hr_grid: None,
            manning_n_grid: None,
            water_mask: None,
            channel_mask: None,
            channel_width_m: None,
            channel_bed_z_m: None,
            channel_bank_z_m: None,
            channel_manning_n: None,
            duration_s: 3600.0,
            threshold_m: 0.15,
            clean_isolated_pits: false,
            tailwater_stops: vec![TailwaterStop { start_s: 0.0, end_s: 3600.0, stage_m: 1.8 }],
            structures: vec![
                HydraulicStructure::FlapGate { cell: 6 * cols + 1, invert_z_m: 0.4, width_m: 6.0, forced_closed: false },
                HydraulicStructure::Inflow {
                    cells: vec![2 * cols + 6, 3 * cols + 6, 4 * cols + 6],
                    q_m3_s: 20.0,
                    start_s: 0.0,
                    end_s: 3600.0,
                },
            ],
            snapshot_interval_s: None,
            outfall_invert_z_m: None,
            dynamic_s1: false,
            mask_ocean: false,
            coastal_surge_crest_m: None,
            z_m: z,
            stops: vec![], // Zero rain — purely 1D->2D river spill + outfall-locked urban plain
        };
        let out = solve_bates_local_inertial(&spec).unwrap();
        assert!(out.mass_residual_rel < 1e-4, "mass residual {}", out.mass_residual_rel);
        assert!(out.final_peak_depth_m > 0.18, "1D->2D spill + outfall lock must flood urban plain, got {}", out.final_peak_depth_m);
        assert!(out.final_flooded_cells >= 6, "expected >=6 flooded cells, got {}", out.final_flooded_cells);
    }

    #[test]
    fn test_ocean_mask_hides_sea_keeps_coastal_land_flood() {
        let cols = 12;
        let rows = 8;
        let mut z = vec![1.0_f32; cols * rows];
        for r in 0..rows {
            for c in 0..4 {
                z[r * cols + c] = 0.0; // open sea on west edge
            }
        }
        let spec = Ff1Spec {
            cols,
            rows,
            dx_m: 30.0,
            manning_n: 0.035,
            drain_mm_hr: 0.0,
            s1_saturation: 0.5,
            drain_mm_hr_grid: None,
            manning_n_grid: None,
            water_mask: None,
            channel_mask: None,
            channel_width_m: None,
            channel_bed_z_m: None,
            channel_bank_z_m: None,
            channel_manning_n: None,
            duration_s: 1800.0,
            threshold_m: 0.15,
            clean_isolated_pits: false,
            tailwater_stops: vec![TailwaterStop { start_s: 0.0, end_s: 1800.0, stage_m: 1.8 }],
            structures: vec![],
            snapshot_interval_s: None,
            outfall_invert_z_m: None,
            dynamic_s1: false,
            mask_ocean: true,
            coastal_surge_crest_m: None,
            z_m: z,
            stops: vec![],
        };
        let out_daily = solve_bates_local_inertial(&spec).unwrap();
        assert_eq!(out_daily.final_depth_2cm[4 * cols + 1], 0, "open-ocean cell must be masked out of flood output");
        assert_eq!(
            out_daily.final_depth_2cm[4 * cols + 5],
            0,
            "normal daily high tide (1.8 m <= 2.35 m surge crest) must not flood dry coastal land"
        );

        let mut spec_surge = spec;
        spec_surge.tailwater_stops = vec![TailwaterStop { start_s: 0.0, end_s: 1800.0, stage_m: 2.8 }];
        let out_surge = solve_bates_local_inertial(&spec_surge).unwrap();
        assert_eq!(out_surge.final_depth_2cm[4 * cols + 1], 0, "open-ocean cell must stay masked during storm surge");
        assert!(out_surge.final_depth_2cm[4 * cols + 5] > 10, "low coastal land cell must flood during 2.8 m storm surge");
    }

    #[test]
    fn test_dynamic_s1_dries_over_sunny_days() {
        let mk = |dyn_s1: bool| Ff1Spec {
            cols: 10,
            rows: 10,
            dx_m: 30.0,
            manning_n: 0.035,
            drain_mm_hr: 40.0,
            s1_saturation: 0.95,
            drain_mm_hr_grid: None,
            manning_n_grid: None,
            water_mask: None,
            channel_mask: None,
            channel_width_m: None,
            channel_bed_z_m: None,
            channel_bank_z_m: None,
            channel_manning_n: None,
            duration_s: 4.0 * 86400.0, // 4 days: 3.5 sunny days then Day 4 rain
            threshold_m: 0.01,
            clean_isolated_pits: false,
            tailwater_stops: vec![],
            structures: vec![],
            snapshot_interval_s: None,
            outfall_invert_z_m: None,
            dynamic_s1: dyn_s1,
            mask_ocean: false,
            coastal_surge_crest_m: None,
            z_m: vec![10.0; 100],
            stops: vec![RainStop { start_s: 3.5 * 86400.0, end_s: 3.5 * 86400.0 + 3600.0, rain_mm_hr: 45.0, corner_rain_mm_hr: None }],
        };
        let static_s1 = solve_bates_local_inertial(&mk(false)).unwrap();
        let dyn_s1 = solve_bates_local_inertial(&mk(true)).unwrap();
        assert!(
            dyn_s1.peak_depth_m < static_s1.peak_depth_m * 0.95,
            "dynamic S1 must dry over 3.5 sunny days (dyn={} vs static={})",
            dyn_s1.peak_depth_m,
            static_s1.peak_depth_m
        );
    }

    #[test]
    fn test_bilinear_spatial_qpf_gradient() {
        let cols = 10;
        let rows = 10;
        let mut z = vec![10.0_f32; cols * rows];
        for r in 0..rows {
            for c in 0..cols {
                if r == 0 || r + 1 == rows || c == 0 || c + 1 == cols {
                    z[r * cols + c] = 20.0;
                }
            }
        }
        let spec = Ff1Spec {
            cols,
            rows,
            dx_m: 30.0,
            manning_n: 0.05,
            drain_mm_hr: 0.0,
            s1_saturation: 1.0,
            drain_mm_hr_grid: None,
            manning_n_grid: None,
            water_mask: None,
            channel_mask: None,
            channel_width_m: None,
            channel_bed_z_m: None,
            channel_bank_z_m: None,
            channel_manning_n: None,
            duration_s: 600.0,
            threshold_m: 0.01,
            clean_isolated_pits: false,
            tailwater_stops: vec![],
            structures: vec![],
            snapshot_interval_s: None,
            outfall_invert_z_m: None,
            dynamic_s1: true,
            mask_ocean: false,
            coastal_surge_crest_m: None,
            z_m: z,
            stops: vec![RainStop {
                start_s: 0.0,
                end_s: 600.0,
                rain_mm_hr: 100.0,
                corner_rain_mm_hr: Some([120.0, 0.0, 120.0, 0.0]),
            }],
        };
        let out = solve_bates_local_inertial(&spec).unwrap();
        assert!(out.mass_residual_rel < 1e-4, "spatial QPF must conserve mass");
        // West side (col 1) receives heavy rain while east side (col 8) stays much drier
        assert!(out.depth_2cm[5 * cols + 1] > out.depth_2cm[5 * cols + 8]);
    }

    #[test]
    fn test_sgc_channel_bankfull_overbank_separation() {
        // 9x9 closed basin with a north-south river channel down col 4 (z_bank = 10.0 m, bankfull = 1.8 m -> z_bed = 8.2 m).
        let cols = 9;
        let rows = 9;
        let mut z = vec![10.0_f32; cols * rows];
        let mut ch = vec![0_u8; cols * rows];
        for r in 0..rows {
            for c in 0..cols {
                if r == 0 || r + 1 == rows || c == 0 || c + 1 == cols {
                    z[r * cols + c] = 20.0;
                } else if c == 4 {
                    ch[r * cols + c] = 2; // river channel (min_bf = 1.8 m)
                }
            }
        }
        // Case A: 1.4 m of water injected into channel (below 1.8 m bankfull) -> 0.0 m overbank flood reported
        let chan_cells: Vec<usize> = (1..rows - 1).map(|r| r * cols + 4).collect();
        let vol_in_channel = 1.4_f32 * (chan_cells.len() as f32) * 900.0;
        let spec_a = Ff1Spec {
            cols,
            rows,
            dx_m: 30.0,
            manning_n: 0.05,
            drain_mm_hr: 0.0,
            s1_saturation: 1.0,
            drain_mm_hr_grid: None,
            manning_n_grid: None,
            water_mask: None,
            channel_mask: Some(ch.clone()),
            channel_width_m: None,
            channel_bed_z_m: None,
            channel_bank_z_m: None,
            channel_manning_n: None,
            duration_s: 300.0,
            threshold_m: 0.05,
            clean_isolated_pits: false,
            tailwater_stops: vec![],
            structures: vec![HydraulicStructure::Inflow {
                cells: chan_cells.clone(),
                q_m3_s: vol_in_channel / 100.0,
                start_s: 0.0,
                end_s: 100.0,
            }],
            snapshot_interval_s: None,
            outfall_invert_z_m: None,
            dynamic_s1: false,
            mask_ocean: false,
            coastal_surge_crest_m: None,
            z_m: z.clone(),
            stops: vec![],
        };
        let out_a = solve_bates_local_inertial(&spec_a).unwrap();
        assert!(out_a.mass_residual_rel < 1e-4);
        assert!(
            out_a.final_peak_depth_m < 0.02,
            "in-channel water below 1.8 m bankfull must report 0 m flood, got {}",
            out_a.final_peak_depth_m
        );

        // Case B: 2.0 m total depth across channel + 0.2 m across interior floodplain -> ~0.2 m overbank everywhere
        let interior_cells = (rows - 2) * (cols - 2);
        let vol_overbank = (1.8_f32 * (chan_cells.len() as f32) + 0.20_f32 * (interior_cells as f32)) * 900.0;
        let spec_b = Ff1Spec {
            structures: vec![HydraulicStructure::Inflow {
                cells: chan_cells,
                q_m3_s: vol_overbank / 100.0,
                start_s: 0.0,
                end_s: 100.0,
            }],
            duration_s: 600.0,
            ..spec_a
        };
        let out_b = solve_bates_local_inertial(&spec_b).unwrap();
        assert!(out_b.mass_residual_rel < 1e-4);
        let ch_ob = (out_b.final_depth_2cm[4 * cols + 4] as f32) * 0.02;
        let soil_ob = (out_b.final_depth_2cm[4 * cols + 3] as f32) * 0.02;
        assert!(
            (ch_ob - 0.20).abs() < 0.06 && (soil_ob - 0.20).abs() < 0.06,
            "overbank depth on channel ({ch_ob:.2} m) and adjacent soil ({soil_ob:.2} m) must both match ~0.20 m"
        );
    }

    #[test]
    fn test_overbank_weir_villemonte_equilibration() {
        let cols = 7;
        let rows = 7;
        let mut z = vec![10.0_f32; cols * rows];
        for r in 0..rows {
            for c in 0..cols {
                if r == 0 || r + 1 == rows || c == 0 || c + 1 == cols {
                    z[r * cols + c] = 20.0;
                }
            }
        }
        // River WSE at 10.30 m over 10.00 m bank crest -> floodplain must equilibrate at <= 0.30 m, never pump uphill
        let spec = Ff1Spec {
            cols,
            rows,
            dx_m: 30.0,
            manning_n: 0.05,
            drain_mm_hr: 0.0,
            s1_saturation: 1.0,
            drain_mm_hr_grid: None,
            manning_n_grid: None,
            water_mask: None,
            channel_mask: None,
            channel_width_m: None,
            channel_bed_z_m: None,
            channel_bank_z_m: None,
            channel_manning_n: None,
            duration_s: 600.0,
            threshold_m: 0.05,
            clean_isolated_pits: false,
            tailwater_stops: vec![],
            structures: vec![HydraulicStructure::OverbankWeir {
                cells: vec![3 * cols + 3],
                river_wse_m: 10.30,
                crest_z_m: 10.00,
                length_m: 30.0,
                start_s: 0.0,
                end_s: 600.0,
            }],
            snapshot_interval_s: None,
            outfall_invert_z_m: None,
            dynamic_s1: false,
            mask_ocean: false,
            coastal_surge_crest_m: None,
            z_m: z,
            stops: vec![],
        };
        let out = solve_bates_local_inertial(&spec).unwrap();
        assert!(out.mass_residual_rel < 1e-4);
        assert!(
            out.final_peak_depth_m > 0.20 && out.final_peak_depth_m <= 0.31,
            "weir must equilibrate at river WSE (0.30 m), got {}",
            out.final_peak_depth_m
        );
    }

    #[test]
    fn test_lindsay_channel_breaching_drains_embankment_dam_and_confluence() {
        let cols = 25;
        let rows = 11;
        let dx = 30.0_f32;
        let mut z = vec![0.0_f32; cols * rows];
        let mut cm = vec![0_u8; cols * rows];
        for r in 0..rows {
            for c in 0..cols {
                let idx = r * cols + c;
                let base_slope = 12.0 - 0.10 * (c as f32);
                let cross = 0.30 * ((r as isize - 5).abs() as f32);
                z[idx] = base_slope + cross;
                if r == 5 {
                    cm[idx] = 2; // main river
                } else if c == 8 && r >= 1 && r < 5 {
                    cm[idx] = 1; // tributary joining at (5, 8)
                }
            }
        }
        // Artificial 2-cell-wide (+2.0 m) road embankment dam across the entire valley at c = 12, 13
        for r in 0..rows {
            z[r * cols + 12] += 2.0;
            z[r * cols + 13] += 2.0;
        }

        // Gate 1: Lindsay (2016) breaching carves embankment along channel and never pond-masks channel cells
        let (z_cond, pond_mask) = condition_dem_priority_flood(&z, Some(&cm), cols, rows, dx, 0.60);
        for i in 0..(cols * rows) {
            if cm[i] > 0 {
                assert_eq!(pond_mask[i], 0, "channel cell {i} must never be masked as a closed pond");
            }
        }
        assert!(
            z_cond[5 * cols + 12] < z_cond[5 * cols + 11]
                && z_cond[5 * cols + 13] < z_cond[5 * cols + 12]
                && z_cond[5 * cols + 14] < z_cond[5 * cols + 13],
            "embankment across main channel must breach monotonically: {:?}",
            (11..=14).map(|c| z_cond[5 * cols + c]).collect::<Vec<_>>()
        );

        // Gate 2: Full SWE run with main + tributary inflow drains cleanly downstream with 0 overbank flood
        let spec = Ff1Spec {
            cols,
            rows,
            dx_m: dx,
            manning_n: 0.045,
            drain_mm_hr: 0.0,
            s1_saturation: 1.0,
            drain_mm_hr_grid: None,
            manning_n_grid: None,
            water_mask: None,
            channel_mask: Some(cm),
            channel_width_m: None,
            channel_bed_z_m: None,
            channel_bank_z_m: None,
            channel_manning_n: None,
            duration_s: 2400.0,
            threshold_m: 0.05,
            clean_isolated_pits: true,
            tailwater_stops: vec![],
            structures: vec![
                HydraulicStructure::Inflow {
                    cells: vec![5 * cols + 1],
                    q_m3_s: 8.0,
                    start_s: 0.0,
                    end_s: 1200.0,
                },
                HydraulicStructure::Inflow {
                    cells: vec![1 * cols + 8],
                    q_m3_s: 2.0,
                    start_s: 0.0,
                    end_s: 1200.0,
                },
            ],
            snapshot_interval_s: None,
            outfall_invert_z_m: None,
            dynamic_s1: false,
            mask_ocean: false,
            coastal_surge_crest_m: None,
            z_m: z,
            stops: vec![],
        };
        let out = solve_bates_local_inertial(&spec).unwrap();
        assert!(
            out.mass_residual_rel < 1e-4,
            "mass residual too high: {}",
            out.mass_residual_rel
        );
        assert!(
            out.mass_out_m3 > 0.70 * out.mass_in_m3,
            "breached river must drain downstream: out={} vs in={}",
            out.mass_out_m3,
            out.mass_in_m3
        );
        assert_eq!(
            out.flooded_cells, 0,
            "in-bank breached channel flow must report 0 overbank flooded cells, peak={}",
            out.peak_depth_m
        );
    }

    #[test]
    fn test_neal2012_sgc_manning_uniform_flow_and_mass_conservation() {
        let cols = 30;
        let rows = 7;
        let dx = 30.0_f32;
        let w_c = 10.0_f32;
        let n_c = 0.030_f32;
        let s0 = 0.002_f32;
        let bf_depth = 3.0_f32;

        let mut z = vec![0.0_f32; cols * rows];
        let mut cw = vec![0.0_f32; cols * rows];
        let mut z_bed = vec![0.0_f32; cols * rows];
        let mut z_bank = vec![0.0_f32; cols * rows];
        let mut cn = vec![n_c; cols * rows];
        for r in 0..rows {
            for c in 0..cols {
                let idx = r * cols + c;
                if c == 0 {
                    // Closed upstream headwall so 100% of Q_in flows downstream along c = 1..cols-1
                    z[idx] = 20.0;
                    z_bank[idx] = 20.0;
                    z_bed[idx] = 20.0;
                    cn[idx] = 0.05;
                    continue;
                }
                let bank_z = 10.0 - s0 * dx * (c as f32);
                z[idx] = bank_z;
                z_bank[idx] = bank_z;
                if r == 3 {
                    cw[idx] = w_c;
                    z_bed[idx] = bank_z - bf_depth;
                } else {
                    z_bed[idx] = bank_z;
                    cn[idx] = 0.05;
                }
            }
        }

        // Case A: Steady in-bank Q = 15 m^3/s -> analytical rectangular Manning normal depth h_n ~= 1.086 m (< 3.0 m)
        let q_in = 15.0_f32;
        let mut h_n = 1.0_f32;
        for _ in 0..30 {
            let a = w_c * h_n;
            let rh = a / (w_c + 2.0 * h_n);
            let q_est = (1.0 / n_c) * a * rh.powf(2.0 / 3.0) * s0.sqrt();
            h_n *= (q_in / q_est).powf(0.6);
        }
        let expected_vol_m3 = ((cols - 1) as f64) * (dx as f64) * (w_c as f64) * (h_n as f64);

        let spec_inbank = Ff1Spec {
            cols,
            rows,
            dx_m: dx,
            manning_n: 0.05,
            drain_mm_hr: 0.0,
            s1_saturation: 1.0,
            drain_mm_hr_grid: None,
            manning_n_grid: None,
            water_mask: None,
            channel_mask: None,
            channel_width_m: Some(cw.clone()),
            channel_bed_z_m: Some(z_bed.clone()),
            channel_bank_z_m: Some(z_bank.clone()),
            channel_manning_n: Some(cn.clone()),
            duration_s: 3000.0,
            threshold_m: 0.05,
            clean_isolated_pits: false,
            tailwater_stops: vec![],
            structures: vec![HydraulicStructure::Inflow {
                cells: vec![3 * cols + 1],
                q_m3_s: q_in,
                start_s: 0.0,
                end_s: 3000.0,
            }],
            snapshot_interval_s: None,
            outfall_invert_z_m: None,
            dynamic_s1: false,
            mask_ocean: false,
            coastal_surge_crest_m: None,
            z_m: z.clone(),
            stops: vec![],
        };
        let out_a = solve_bates_local_inertial(&spec_inbank).unwrap();
        assert!(
            out_a.mass_residual_rel < 1e-4,
            "SGC in-bank mass residual too high: {}",
            out_a.mass_residual_rel
        );
        assert_eq!(
            out_a.peak_depth_m, 0.0,
            "in-bank SGC flow (h_n={h_n:.2}m < 3.0m) must report 0.0 m overbank flood"
        );
        let vol_err_rel = ((out_a.mass_stored_m3 - expected_vol_m3) / expected_vol_m3).abs();
        assert!(
            vol_err_rel < 0.15,
            "SGC steady stored volume {:.1} m3 should match analytical Manning {:.1} m3 (h_n={:.3} m, err={:.1}%)",
            out_a.mass_stored_m3,
            expected_vol_m3,
            h_n,
            vol_err_rel * 100.0
        );

        // Case B: Overbank Q = 110 m^3/s (above bankfull ~69 m^3/s) -> spills onto adjacent floodplain with exact mass conservation
        let spec_overbank = Ff1Spec {
            structures: vec![HydraulicStructure::Inflow {
                cells: vec![3 * cols + 1],
                q_m3_s: 110.0,
                start_s: 0.0,
                end_s: 1800.0,
            }],
            duration_s: 1800.0,
            ..spec_inbank
        };
        let out_b = solve_bates_local_inertial(&spec_overbank).unwrap();
        assert!(
            out_b.mass_residual_rel < 1e-4,
            "SGC overbank mass residual too high: {}",
            out_b.mass_residual_rel
        );
        assert!(
            out_b.peak_depth_m > 0.15 && out_b.flooded_cells > 0,
            "overbank Q=110 m3/s must spill onto floodplain, got peak={} cells={}",
            out_b.peak_depth_m,
            out_b.flooded_cells
        );
    }

    #[test]
    fn test_neal2012_sgc_m1_backwater_profile() {
        let cols = 24;
        let rows = 7;
        let dx = 30.0_f32;
        let w_c = 10.0_f32;
        let s0 = 0.001_f32;
        let bf_depth = 2.5_f32;

        let mut z = vec![0.0_f32; cols * rows];
        let mut cw = vec![0.0_f32; cols * rows];
        let mut z_bed = vec![0.0_f32; cols * rows];
        let mut z_bank = vec![0.0_f32; cols * rows];
        for r in 0..rows {
            for c in 0..cols {
                let idx = r * cols + c;
                let bed_z = 5.0 - s0 * dx * (c as f32);
                let bank_z = bed_z + bf_depth;
                z[idx] = bank_z;
                z_bank[idx] = bank_z;
                if r == 3 {
                    cw[idx] = w_c;
                    z_bed[idx] = bed_z;
                } else {
                    z_bed[idx] = bank_z;
                }
            }
        }

        let base = Ff1Spec {
            cols,
            rows,
            dx_m: dx,
            manning_n: 0.05,
            drain_mm_hr: 0.0,
            s1_saturation: 1.0,
            drain_mm_hr_grid: None,
            manning_n_grid: None,
            water_mask: None,
            channel_mask: None,
            channel_width_m: Some(cw),
            channel_bed_z_m: Some(z_bed),
            channel_bank_z_m: Some(z_bank),
            channel_manning_n: None,
            duration_s: 2400.0,
            threshold_m: 0.05,
            clean_isolated_pits: false,
            tailwater_stops: vec![],
            structures: vec![HydraulicStructure::Inflow {
                cells: vec![3 * cols],
                q_m3_s: 10.0,
                start_s: 0.0,
                end_s: 2400.0,
            }],
            snapshot_interval_s: None,
            outfall_invert_z_m: None,
            dynamic_s1: false,
            mask_ocean: false,
            coastal_surge_crest_m: None,
            z_m: z,
            stops: vec![],
        };
        let free_out = solve_bates_local_inertial(&base).unwrap();
        let m1_spec = Ff1Spec {
            tailwater_stops: vec![TailwaterStop {
                start_s: 0.0,
                end_s: 2400.0,
                stage_m: 6.20, // 1.89 m above downstream bed (4.31 m), still below bank (6.81 m)
            }],
            ..base
        };
        let m1_out = solve_bates_local_inertial(&m1_spec).unwrap();
        assert!(m1_out.mass_residual_rel < 1e-4);
        assert_eq!(m1_out.peak_depth_m, 0.0, "M1 backwater below bank must report 0 overbank flood");
        assert!(
            m1_out.mass_stored_m3 > free_out.mass_stored_m3 * 1.35,
            "M1 backwater stored volume ({:.1} m3) must exceed free-outflow ({:.1} m3) by >35%",
            m1_out.mass_stored_m3,
            free_out.mass_stored_m3
        );
    }

    #[test]
    fn test_water_mask_never_dams_channel_and_overbank_weir_sgc_no_overshoot() {
        // Case A: WorldCover-80 water_mask=1 overlapping middle of a sloping river must NOT dam SGC flow
        let cols = 20;
        let rows = 7;
        let dx = 30.0_f32;
        let mut z = vec![0.0_f32; cols * rows];
        let mut cm = vec![0_u8; cols * rows];
        let mut wm = vec![0_u8; cols * rows];
        for r in 0..rows {
            for c in 0..cols {
                let idx = r * cols + c;
                z[idx] = 10.0 - 0.08 * (c as f32) + 0.3 * ((r as isize - 3).abs() as f32);
                if r == 3 {
                    cm[idx] = 2;
                    if c >= 8 && c <= 12 {
                        wm[idx] = 1; // WorldCover-80 overlapping wide river reach
                    }
                }
            }
        }
        let spec_a = Ff1Spec {
            cols,
            rows,
            dx_m: dx,
            manning_n: 0.045,
            drain_mm_hr: 0.0,
            s1_saturation: 1.0,
            drain_mm_hr_grid: None,
            manning_n_grid: None,
            water_mask: Some(wm),
            channel_mask: Some(cm),
            channel_width_m: None,
            channel_bed_z_m: None,
            channel_bank_z_m: None,
            channel_manning_n: None,
            duration_s: 1800.0,
            threshold_m: 0.05,
            clean_isolated_pits: true,
            tailwater_stops: vec![],
            structures: vec![HydraulicStructure::Inflow {
                cells: vec![3 * cols + 1],
                q_m3_s: 10.0,
                start_s: 0.0,
                end_s: 900.0,
            }],
            snapshot_interval_s: None,
            outfall_invert_z_m: None,
            dynamic_s1: false,
            mask_ocean: false,
            coastal_surge_crest_m: None,
            z_m: z,
            stops: vec![],
        };
        let out_a = solve_bates_local_inertial(&spec_a).unwrap();
        assert!(out_a.mass_residual_rel < 1e-4);
        assert!(
            out_a.mass_out_m3 > 0.70 * out_a.mass_in_m3,
            "water_mask on channel must not dam river: out={} vs in={}",
            out_a.mass_out_m3,
            out_a.mass_in_m3
        );
        assert_eq!(out_a.flooded_cells, 0, "undammed in-bank channel must report 0 flooded cells");

        // Case B: OverbankWeir on narrow SGC channel (f_w = 0.2) must equilibrate <= 0.31 m without overshoot
        let cols_b = 7;
        let rows_b = 7;
        let mut z_b = vec![10.0_f32; cols_b * rows_b];
        let mut cw_b = vec![0.0_f32; cols_b * rows_b];
        let mut zb_b = vec![10.0_f32; cols_b * rows_b];
        let mut zbk_b = vec![10.0_f32; cols_b * rows_b];
        for r in 0..rows_b {
            for c in 0..cols_b {
                let idx = r * cols_b + c;
                if r == 0 || r + 1 == rows_b || c == 0 || c + 1 == cols_b {
                    z_b[idx] = 20.0;
                    zb_b[idx] = 20.0;
                    zbk_b[idx] = 20.0;
                } else if c == 3 {
                    cw_b[idx] = 6.0; // f_w = 0.2
                    zb_b[idx] = 8.0;
                    zbk_b[idx] = 10.0;
                }
            }
        }
        let spec_b = Ff1Spec {
            cols: cols_b,
            rows: rows_b,
            dx_m: 30.0,
            manning_n: 0.05,
            drain_mm_hr: 0.0,
            s1_saturation: 1.0,
            drain_mm_hr_grid: None,
            manning_n_grid: None,
            water_mask: None,
            channel_mask: None,
            channel_width_m: Some(cw_b),
            channel_bed_z_m: Some(zb_b),
            channel_bank_z_m: Some(zbk_b),
            channel_manning_n: None,
            duration_s: 600.0,
            threshold_m: 0.05,
            clean_isolated_pits: false,
            tailwater_stops: vec![],
            structures: vec![HydraulicStructure::OverbankWeir {
                cells: vec![3 * cols_b + 3],
                river_wse_m: 10.30,
                crest_z_m: 10.00,
                length_m: 30.0,
                start_s: 0.0,
                end_s: 600.0,
            }],
            snapshot_interval_s: None,
            outfall_invert_z_m: None,
            dynamic_s1: false,
            mask_ocean: false,
            coastal_surge_crest_m: None,
            z_m: z_b,
            stops: vec![],
        };
        let out_b = solve_bates_local_inertial(&spec_b).unwrap();
        assert!(out_b.mass_residual_rel < 1e-4);
        assert!(
            out_b.peak_depth_m <= 0.32,
            "OverbankWeir on narrow SGC cell must not overshoot 0.30 m WSE, got {}",
            out_b.peak_depth_m
        );
    }

    #[test]
    fn test_almeida_theta_stabilizes_deep_tidal_sgc_river() {
        // Wide (9-cell = 270 m), deep (bf=4.5 m) tidal river with z_m=0.5 m water surface
        // and z_bank=4.5 m adjacent riverbanks.
        let rows = 15;
        let cols = 30;
        let n = rows * cols;
        let mut z = vec![5.5_f32; n];
        let mut cm = vec![0_u8; n];
        let mut cw = vec![0.0_f32; n];
        let mut z_bed = vec![5.5_f32; n];
        let mut z_bank = vec![5.5_f32; n];
        for r in 3..=11 {
            for c in 0..cols {
                let i = r * cols + c;
                z[i] = 0.5;
                cm[i] = 2;
                cw[i] = 30.0;
                z_bank[i] = 4.5;
                z_bed[i] = 0.0; // bf = 4.5 m below z_bank=4.5 m
            }
        }
        // Low-lying creek mouth pocket (z=2.0 m) adjacent to 4.5 m-banked river:
        // runoff must drain freely into river (no artificial levee wall at z_bank=4.5 m).
        let pocket = 2 * cols + 15;
        z[pocket] = 2.0;
        z_bank[pocket] = 2.0;
        z_bed[pocket] = 2.0;
        // Case A: Normal high tide (1.8 m MSL < z_bank 4.5 m) + moderate rain (30 mm/hr for 1h)
        let spec_inbank = Ff1Spec {
            cols,
            rows,
            dx_m: 30.0,
            manning_n: 0.05,
            drain_mm_hr: 5.0,
            s1_saturation: 0.5,
            drain_mm_hr_grid: None,
            manning_n_grid: None,
            water_mask: None,
            channel_mask: Some(cm.clone()),
            channel_width_m: Some(cw.clone()),
            channel_bed_z_m: Some(z_bed.clone()),
            channel_bank_z_m: Some(z_bank.clone()),
            channel_manning_n: None,
            duration_s: 1800.0,
            threshold_m: 0.10,
            clean_isolated_pits: true,
            tailwater_stops: vec![TailwaterStop {
                start_s: 0.0,
                end_s: 1800.0,
                stage_m: 1.8,
            }],
            structures: vec![],
            snapshot_interval_s: None,
            outfall_invert_z_m: None,
            dynamic_s1: false,
            mask_ocean: false,
            coastal_surge_crest_m: None,
            z_m: z.clone(),
            stops: vec![RainStop {
                start_s: 0.0,
                end_s: 1800.0,
                rain_mm_hr: 30.0,
                corner_rain_mm_hr: None,
            }],
        };
        let out_a = solve_bates_local_inertial(&spec_inbank).unwrap();
        assert!(out_a.mass_residual_rel < 1e-4, "mass res {}", out_a.mass_residual_rel);
        assert!(
            out_a.peak_depth_m < 0.05,
            "normal 1.8 m tide inside 4.5 m banked river must remain in-bank (no checkerboard), got {} m",
            out_a.peak_depth_m
        );

        // Case B: Extreme surge (5.2 m MSL > z_bank 4.5 m) must stay smooth (~0.70 m) without checkerboard spikes
        let mut spec_surge = spec_inbank;
        spec_surge.tailwater_stops = vec![TailwaterStop {
            start_s: 0.0,
            end_s: 1800.0,
            stage_m: 5.2,
        }];
        spec_surge.stops = vec![];
        let out_b = solve_bates_local_inertial(&spec_surge).unwrap();
        assert!(out_b.mass_residual_rel < 1e-4, "surge mass res {}", out_b.mass_residual_rel);
        let mid_river_final = out_b.final_depth_2cm[7 * cols + 15] as f32 * 0.02;
        let mid_river_peak = out_b.depth_2cm[7 * cols + 15] as f32 * 0.02;
        assert!(
            mid_river_final >= 0.20 && mid_river_final <= 1.00 && mid_river_peak <= 1.20,
            "5.2 m surge over 4.5 m bank must settle near 0.70 m without checkerboard, got final={} m peak={} m",
            mid_river_final,
            mid_river_peak
        );
        let pocket_d = out_b.depth_2cm[pocket] as f32 * 0.02;
        assert!(
            pocket_d >= 2.5 && pocket_d <= 3.3,
            "5.2 m surge into z=2.0 m creek pocket must equilibrate near 3.2 m, got {} m",
            pocket_d
        );
    }
}
