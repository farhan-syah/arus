//! Deterministic D8 flow direction and topological upstream accumulation.

use std::collections::VecDeque;

use super::grid::{TerrainRaster, spherical_cell_area_m2};

/// Eight-neighbor offsets ordered clockwise from north-west (`0..=7`).
pub const D8_OFFSETS: [(isize, isize); 8] = [
    (-1, -1),
    (-1, 0),
    (-1, 1),
    (0, 1),
    (1, 1),
    (1, 0),
    (1, -1),
    (0, -1),
];

/// D8 direction (`Some(0..=7)` or `None` for outlet/sink/nodata) and contributing area (`m²`).
#[derive(Debug, Clone, PartialEq)]
pub struct D8FlowGrid {
    pub direction: TerrainRaster<Option<u8>>,
    pub downstream_index: TerrainRaster<Option<usize>>,
    pub cell_area_m2: TerrainRaster<f64>,
    pub contributing_area_m2: TerrainRaster<f64>,
}

/// Computes deterministic steepest-descent D8 directions and upstream contributing areas.
pub fn compute_d8_flow_and_accumulation(
    elev: &TerrainRaster<f64>,
    valid_mask: &TerrainRaster<bool>,
) -> D8FlowGrid {
    let rows = elev.rows;
    let cols = elev.cols;
    let n = rows * cols;
    let mut dir = vec![None; n];
    let mut ds_idx = vec![None; n];
    let mut cell_area = vec![0.0_f64; n];

    for r in 0..rows {
        let bbox = elev.bounds.cell_bbox(rows, cols, r, 0);
        let row_area = spherical_cell_area_m2(bbox[0], bbox[1], bbox[2], bbox[3]);
        for c in 0..cols {
            let idx = r * cols + c;
            cell_area[idx] = row_area;
            if !valid_mask.data[idx] {
                continue;
            }
            let z0 = elev.data[idx];
            let mut best_slope = 0.0_f64;
            let mut best_dir: Option<u8> = None;
            let mut best_ds: Option<usize> = None;
            for (k, &(dr, dc)) in D8_OFFSETS.iter().enumerate() {
                let nr = r as isize + dr;
                let nc = c as isize + dc;
                if nr < 0 || nc < 0 || nr >= rows as isize || nc >= cols as isize {
                    continue;
                }
                let nidx = nr as usize * cols + nc as usize;
                if !valid_mask.data[nidx] {
                    continue;
                }
                let dist = if dr != 0 && dc != 0 {
                    std::f64::consts::SQRT_2
                } else {
                    1.0
                };
                let slope = (z0 - elev.data[nidx]) / dist;
                // Deterministic tie-breaking: strictly greater slope wins (lowest offset index).
                if slope > best_slope {
                    best_slope = slope;
                    best_dir = Some(k as u8);
                    best_ds = Some(nidx);
                }
            }
            dir[idx] = best_dir;
            ds_idx[idx] = best_ds;
        }
    }

    let mut in_deg = vec![0usize; n];
    for &d in &ds_idx {
        if let Some(t) = d {
            in_deg[t] += 1;
        }
    }
    let mut accum = cell_area.clone();
    let mut queue = VecDeque::new();
    for i in 0..n {
        if !valid_mask.data[i] {
            accum[i] = 0.0;
        } else if in_deg[i] == 0 {
            queue.push_back(i);
        }
    }
    while let Some(u) = queue.pop_front() {
        if let Some(v) = ds_idx[u] {
            accum[v] += accum[u];
            in_deg[v] -= 1;
            if in_deg[v] == 0 {
                queue.push_back(v);
            }
        }
    }

    D8FlowGrid {
        direction: TerrainRaster {
            rows,
            cols,
            bounds: elev.bounds,
            data: dir,
        },
        downstream_index: TerrainRaster {
            rows,
            cols,
            bounds: elev.bounds,
            data: ds_idx,
        },
        cell_area_m2: TerrainRaster {
            rows,
            cols,
            bounds: elev.bounds,
            data: cell_area,
        },
        contributing_area_m2: TerrainRaster {
            rows,
            cols,
            bounds: elev.bounds,
            data: accum,
        },
    }
}
