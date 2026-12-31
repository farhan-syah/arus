//! Priority-Flood depression filling preserving the raw unconditioned elevation surface.

use std::cmp::Ordering;
use std::collections::BinaryHeap;

use super::grid::TerrainRaster;

#[derive(Debug, Clone, Copy)]
struct HeapNode {
    elev: f64,
    idx: usize,
}

impl PartialEq for HeapNode {
    fn eq(&self, other: &Self) -> bool {
        self.elev.to_bits() == other.elev.to_bits() && self.idx == other.idx
    }
}

impl Eq for HeapNode {}

impl PartialOrd for HeapNode {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for HeapNode {
    fn cmp(&self, other: &Self) -> Ordering {
        // Min-heap order by elevation, deterministic tie-break by linear index.
        other
            .elev
            .total_cmp(&self.elev)
            .then_with(|| other.idx.cmp(&self.idx))
    }
}

/// Result of Priority-Flood conditioning retaining both raw and conditioned DEMs.
#[derive(Debug, Clone, PartialEq)]
pub struct ConditionedDem {
    pub raw_elevation_m: TerrainRaster<f64>,
    pub conditioned_elevation_m: TerrainRaster<f64>,
    pub conditioning_depth_m: TerrainRaster<f64>,
    pub valid_mask: TerrainRaster<bool>,
}

const NEIGHBORS_8: [(isize, isize); 8] = [
    (-1, -1),
    (-1, 0),
    (-1, 1),
    (0, -1),
    (0, 1),
    (1, -1),
    (1, 0),
    (1, 1),
];

/// Runs Barnes-style Priority-Flood depression filling over `raw_dem` with optional channel burn.
///
/// The original `raw_dem` is preserved unmodified in `ConditionedDem::raw_elevation_m`.
pub fn priority_flood_fill(
    raw_dem: &TerrainRaster<f64>,
    valid_mask: &TerrainRaster<bool>,
    burn_mask: Option<&TerrainRaster<bool>>,
    burn_depth_m: f64,
    eps_m: f64,
) -> ConditionedDem {
    let rows = raw_dem.rows;
    let cols = raw_dem.cols;
    let n = rows * cols;
    let burn = if burn_depth_m.is_finite() && burn_depth_m > 0.0 {
        burn_depth_m
    } else {
        0.0
    };
    let eps = if eps_m.is_finite() && eps_m >= 0.0 {
        eps_m
    } else {
        1e-4
    };

    let mut working = raw_dem.data.clone();
    if let Some(bm) = burn_mask
        && burn > 0.0
    {
        for i in 0..n {
            if valid_mask.data[i] && bm.data[i] {
                working[i] -= burn;
            }
        }
    }

    let mut filled = working.clone();
    let mut closed = vec![false; n];
    let mut heap = BinaryHeap::new();

    for r in 0..rows {
        for c in 0..cols {
            let idx = r * cols + c;
            if !valid_mask.data[idx] {
                closed[idx] = true;
                continue;
            }
            let on_edge = r == 0 || r + 1 == rows || c == 0 || c + 1 == cols;
            if on_edge {
                closed[idx] = true;
                heap.push(HeapNode {
                    elev: working[idx],
                    idx,
                });
            }
        }
    }

    while let Some(node) = heap.pop() {
        let r = node.idx / cols;
        let c = node.idx % cols;
        let cur_elev = filled[node.idx];
        for &(dr, dc) in &NEIGHBORS_8 {
            let nr = r as isize + dr;
            let nc = c as isize + dc;
            if nr < 0 || nc < 0 || nr >= rows as isize || nc >= cols as isize {
                continue;
            }
            let nidx = nr as usize * cols + nc as usize;
            if closed[nidx] {
                continue;
            }
            closed[nidx] = true;
            let target = (cur_elev + eps).max(working[nidx]);
            filled[nidx] = target;
            heap.push(HeapNode {
                elev: target,
                idx: nidx,
            });
        }
    }

    let mut depth = vec![0.0_f64; n];
    for i in 0..n {
        if valid_mask.data[i] {
            depth[i] = filled[i] - raw_dem.data[i];
        }
    }

    ConditionedDem {
        raw_elevation_m: raw_dem.clone(),
        conditioned_elevation_m: TerrainRaster {
            rows,
            cols,
            bounds: raw_dem.bounds,
            data: filled,
        },
        conditioning_depth_m: TerrainRaster {
            rows,
            cols,
            bounds: raw_dem.bounds,
            data: depth,
        },
        valid_mask: valid_mask.clone(),
    }
}
