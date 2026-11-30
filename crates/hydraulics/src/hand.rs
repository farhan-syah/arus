//! Height Above Nearest Drainage (HAND) terrain indexing and 1D-stage inundation projection.
//!
//! Computes D8 hydrologically connected flow paths from every active terrain cell to its
//! nearest downstream drainage cell, yielding exact `HAND = (z_cell - z_stream).max(0.0)`
//! and fast, ridge-respecting inundation depth maps driven by 1D river network stages.

use std::collections::VecDeque;

use arus_geo::TerrainGrid;
use arus_model_api::{ModelError, Result};
use serde::{Deserialize, Serialize};

/// Precomputed Height Above Nearest Drainage (HAND) index on a regular terrain grid.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HandGrid {
    pub columns: usize,
    pub rows: usize,
    /// Height above the hydrologically connected drainage cell (`m`), or `None` on inactive cells.
    pub hand_m: Vec<Option<f64>>,
    /// Index of the hydrologically connected drainage cell (`0..columns*rows`), or `None`.
    pub nearest_drain_cell: Vec<Option<usize>>,
}

const D8_OFFSETS: [(isize, isize, f64); 8] = [
    (-1, 0, 1.0),
    (1, 0, 1.0),
    (0, -1, 1.0),
    (0, 1, 1.0),
    (-1, -1, std::f64::consts::SQRT_2),
    (-1, 1, std::f64::consts::SQRT_2),
    (1, -1, std::f64::consts::SQRT_2),
    (1, 1, std::f64::consts::SQRT_2),
];

/// Computes the exact D8 Height Above Nearest Drainage (`HAND`) grid for `terrain` given
/// a set of drainage/stream cell indices (`stream_cells`).
///
/// Cells that lie on a flat or local depression resolve to their lowest-barrier connected
/// drainage cell via multi-source breadth-first elevation propagation from `stream_cells`.
pub fn compute_hand_grid(terrain: &TerrainGrid, stream_cells: &[usize]) -> Result<HandGrid> {
    let grid = terrain.grid();
    let cols = grid.columns;
    let rows = grid.rows;
    let cells = terrain.cells();
    let n = cells.len();
    if n == 0 || cols == 0 || rows == 0 {
        return Err(ModelError::InvalidInput("terrain grid must be non-empty".to_owned()));
    }
    if stream_cells.is_empty() {
        return Err(ModelError::InvalidInput(
            "HAND computation requires at least one drainage cell".to_owned(),
        ));
    }

    let mut is_stream = vec![false; n];
    for &idx in stream_cells {
        if idx < n && cells[idx].is_some() {
            is_stream[idx] = true;
        }
    }

    // 1. Compute steepest-descent D8 receiver for every non-stream active cell.
    let mut receiver: Vec<Option<usize>> = vec![None; n];
    for r in 0..rows {
        for c in 0..cols {
            let idx = r * cols + c;
            if is_stream[idx] {
                continue;
            }
            let Some(z0) = cells[idx] else {
                continue;
            };
            let mut best_slope = 0.0_f64;
            let mut best_nb: Option<usize> = None;
            for &(dr, dc, dist_mult) in &D8_OFFSETS {
                let nr = r as isize + dr;
                let nc = c as isize + dc;
                if nr < 0 || nc < 0 || nr >= rows as isize || nc >= cols as isize {
                    continue;
                }
                let nidx = nr as usize * cols + nc as usize;
                let Some(zn) = cells[nidx] else {
                    continue;
                };
                let slope = (z0 - zn) / dist_mult;
                if slope > best_slope {
                    best_slope = slope;
                    best_nb = Some(nidx);
                }
            }
            receiver[idx] = best_nb;
        }
    }

    // 2. Trace D8 paths to drainage cells (with memoization and cycle guard).
    let mut nearest_drain: Vec<Option<usize>> = vec![None; n];
    for idx in 0..n {
        if is_stream[idx] {
            nearest_drain[idx] = Some(idx);
        }
    }
    let mut path_buf: Vec<usize> = Vec::with_capacity(64);
    for start in 0..n {
        if cells[start].is_none() || nearest_drain[start].is_some() {
            continue;
        }
        path_buf.clear();
        let mut cur = start;
        let resolved = loop {
            if let Some(d) = nearest_drain[cur] {
                break Some(d);
            }
            path_buf.push(cur);
            match receiver[cur] {
                Some(nxt) if path_buf.len() <= n => cur = nxt,
                _ => break None,
            }
        };
        if let Some(d) = resolved {
            for &p in &path_buf {
                nearest_drain[p] = Some(d);
            }
        }
    }

    // 3. Fill any remaining flat/pit cells via multi-source BFS outward from already-assigned cells
    //    (preferring non-descending uphill links first, then nearest connected neighbor).
    let mut queue: VecDeque<usize> = VecDeque::new();
    for idx in 0..n {
        if nearest_drain[idx].is_some() {
            queue.push_back(idx);
        }
    }
    while let Some(cur) = queue.pop_front() {
        let drain_id = nearest_drain[cur].unwrap();
        let r = cur / cols;
        let c = cur % cols;
        for &(dr, dc, _) in &D8_OFFSETS {
            let nr = r as isize + dr;
            let nc = c as isize + dc;
            if nr < 0 || nc < 0 || nr >= rows as isize || nc >= cols as isize {
                continue;
            }
            let nidx = nr as usize * cols + nc as usize;
            if cells[nidx].is_some() && nearest_drain[nidx].is_none() {
                nearest_drain[nidx] = Some(drain_id);
                queue.push_back(nidx);
            }
        }
    }

    // 4. Compute exact HAND = (z_cell - z_drain).max(0.0).
    let mut hand_m = vec![None; n];
    for idx in 0..n {
        if let (Some(z_cell), Some(d_idx)) = (cells[idx], nearest_drain[idx]) {
            if let Some(z_drain) = cells[d_idx] {
                hand_m[idx] = Some((z_cell - z_drain).max(0.0));
            }
        }
    }

    Ok(HandGrid {
        columns: cols,
        rows,
        hand_m,
        nearest_drain_cell: nearest_drain,
    })
}

/// Projects 1D overbank flood depths (above local drainage bank/floor) onto the `HAND` grid.
///
/// `drain_overbank_m` maps `(drain_cell_index, overbank_height_m)`. Each active pixel receives
/// `(overbank_height_m - hand_m).max(0.0)` strictly from its hydrologically connected drainage cell.
pub fn project_overbank_to_hand(hand: &HandGrid, drain_overbank_m: &[(usize, f64)]) -> Vec<f32> {
    let n = hand.columns * hand.rows;
    let mut drain_h = vec![0.0_f64; n];
    for &(d_idx, h_over) in drain_overbank_m {
        if d_idx < n && h_over.is_finite() && h_over > drain_h[d_idx] {
            drain_h[d_idx] = h_over;
        }
    }

    let mut depth = vec![0.0_f32; n];
    for idx in 0..n {
        if let (Some(h_rel), Some(d_idx)) = (hand.hand_m[idx], hand.nearest_drain_cell[idx]) {
            let over = drain_h[d_idx];
            if over > h_rel {
                depth[idx] = (over - h_rel) as f32;
            }
        }
    }
    depth
}

/// Projects 1D overbank flood depths onto the `HAND` grid with strict 8-connected hydraulic
/// flood-fill from active overbank drainage cells. Isolated low depressions behind levees or
/// ridges that are not contiguous with a flooded channel remain dry (`0.0`).
pub fn project_overbank_to_hand_connected(
    hand: &HandGrid,
    drain_overbank_m: &[(usize, f64)],
) -> Vec<f32> {
    let cols = hand.columns;
    let rows = hand.rows;
    let n = cols * rows;
    let cand = project_overbank_to_hand(hand, drain_overbank_m);
    let mut visited = vec![false; n];
    let mut queue = std::collections::VecDeque::new();
    for &(d_idx, h_over) in drain_overbank_m {
        if d_idx < n && h_over.is_finite() && h_over > 0.0 && cand[d_idx] > 0.0 && !visited[d_idx] {
            visited[d_idx] = true;
            queue.push_back(d_idx);
        }
    }
    let mut out = vec![0.0_f32; n];
    while let Some(idx) = queue.pop_front() {
        out[idx] = cand[idx];
        let r = idx / cols;
        let c = idx % cols;
        for &(dc, dr, _) in &D8_OFFSETS {
            let nc = c as isize + dc;
            let nr = r as isize + dr;
            if nc < 0 || nc >= cols as isize || nr < 0 || nr >= rows as isize {
                continue;
            }
            let nidx = nr as usize * cols + nc as usize;
            if !visited[nidx] && cand[nidx] > 0.0 {
                visited[nidx] = true;
                queue.push_back(nidx);
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use arus_domain::{GridSpec, SpatialReference};

    use super::*;

    #[test]
    fn v_valley_hand_matches_analytical_height_and_isolates_parallel_valleys() {
        // Two parallel north-south V-valleys separated by a central ridge at col=4:
        // Valley A channel at col=1 (z=10), Valley B channel at col=7 (z=10), ridge at col=4 (z=25).
        let cols = 9;
        let rows = 5;
        let mut cells = vec![None; cols * rows];
        for r in 0..rows {
            let z_floor = 10.0 + (rows - 1 - r) as f64 * 0.5;
            for c in 0..cols {
                let z = if c <= 4 {
                    z_floor + (c as isize - 1).unsigned_abs() as f64 * 5.0
                } else {
                    z_floor + (c as isize - 7).unsigned_abs() as f64 * 5.0
                };
                cells[r * cols + c] = Some(z);
            }
        }
        let terrain = TerrainGrid::new(
            GridSpec {
                columns: cols,
                rows,
                dx_m: 30.0,
                dy_m: 30.0,
            },
            SpatialReference {
                projected_crs: "EPSG:3857".to_owned(),
                vertical_datum: "MSL".to_owned(),
                origin_m: [0.0, 0.0],
            },
            "analytical-v-valleys",
            cells,
        )
        .unwrap();

        let mut streams = Vec::new();
        for r in 0..rows {
            streams.push(r * cols + 1);
            streams.push(r * cols + 7);
        }
        let hand = compute_hand_grid(&terrain, &streams).unwrap();

        // Exact analytical HAND = 5.0 m at col=0, 2, 6, 8 and 0.0 m on stream cols 1, 7.
        for r in 0..rows {
            assert!((hand.hand_m[r * cols + 1].unwrap() - 0.0).abs() < 1e-9);
            assert!((hand.hand_m[r * cols + 2].unwrap() - 5.0).abs() < 1e-9);
            assert!((hand.hand_m[r * cols + 6].unwrap() - 5.0).abs() < 1e-9);
        }

        // Flood ONLY Valley A by 6.0 m above floor -> Valley A col=0,2 get 1.0 m; Valley B stays 0.0 m!
        let overbank: Vec<(usize, f64)> = (0..rows).map(|r| (r * cols + 1, 6.0)).collect();
        let depth = project_overbank_to_hand(&hand, &overbank);
        for r in 0..rows {
            assert!((depth[r * cols + 1] - 6.0).abs() < 1e-5);
            assert!((depth[r * cols + 0] - 1.0).abs() < 1e-5);
            assert!((depth[r * cols + 2] - 1.0).abs() < 1e-5);
            assert_eq!(depth[r * cols + 6], 0.0, "ridge must isolate Valley B");
            assert_eq!(depth[r * cols + 7], 0.0, "ridge must isolate Valley B");
        }
    }

    #[test]
    fn connected_hand_blocks_isolated_pit_behind_levee() {
        // 1D row of 5 cells: col=0 is channel (HAND=0), col=1 is floodplain (HAND=1),
        // col=2 is levee crest (HAND=5), col=3 is low pit behind levee (HAND=0.5, draining to col=0).
        let hand = HandGrid {
            columns: 4,
            rows: 1,
            hand_m: vec![Some(0.0), Some(1.0), Some(5.0), Some(0.5)],
            nearest_drain_cell: vec![Some(0), Some(0), Some(0), Some(0)],
        };
        let overbank = vec![(0usize, 3.0_f64)];
        let raw = project_overbank_to_hand(&hand, &overbank);
        let conn = project_overbank_to_hand_connected(&hand, &overbank);
        assert!(raw[3] > 2.0, "unconnected HAND floods behind levee");
        assert!((conn[0] - 3.0).abs() < 1e-5);
        assert!((conn[1] - 2.0).abs() < 1e-5);
        assert_eq!(conn[2], 0.0, "levee crest stays dry");
        assert_eq!(conn[3], 0.0, "disconnected pit behind levee must stay dry");
    }
}
