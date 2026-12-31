//! Deterministic first-downstream-reach ownership assignment and halo merging.

use super::flow::D8FlowGrid;
use super::grid::TerrainRaster;

/// Explicit ownership class assigned to every terrain cell.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CellOwnershipClass {
    Confirmed,
    Ambiguous,
    Ocean,
    Nodata,
    ExternalDomain,
    Unresolved,
}

/// Complete ownership raster output with explicit cell classes and owner IDs.
#[derive(Debug, Clone, PartialEq)]
pub struct OwnershipResult {
    pub owner_reach: TerrainRaster<Option<u32>>,
    pub class: TerrainRaster<CellOwnershipClass>,
}

/// Halo boundary strip exchanged between adjacent tiled terrain runs.
#[derive(Debug, Clone, PartialEq)]
pub struct OwnershipTileHalo {
    pub edge_indices: Vec<usize>,
    pub owner_reach: Vec<Option<u32>>,
    pub class: Vec<CellOwnershipClass>,
}

/// Merges a neighboring tile's halo boundary into `target` deterministically.
pub fn merge_halo_boundary(target: &mut OwnershipResult, halo: &OwnershipTileHalo) {
    for (k, &idx) in halo.edge_indices.iter().enumerate() {
        if idx >= target.owner_reach.data.len() {
            continue;
        }
        if target.class.data[idx] == CellOwnershipClass::ExternalDomain
            && halo.class[k] == CellOwnershipClass::Confirmed
        {
            target.owner_reach.data[idx] = halo.owner_reach[k];
            target.class.data[idx] = CellOwnershipClass::Confirmed;
        }
    }
}

/// Assigns every terrain cell to the first canonical reach encountered downstream along D8 flow.
///
/// Order-invariant: `reach_seed` values are canonical integer reach IDs, not input array indices.
pub fn assign_first_downstream_owner(
    flow: &D8FlowGrid,
    valid_mask: &TerrainRaster<bool>,
    ocean_mask: Option<&TerrainRaster<bool>>,
    reach_seed: &TerrainRaster<Option<u32>>,
) -> OwnershipResult {
    let rows = valid_mask.rows;
    let cols = valid_mask.cols;
    let n = rows * cols;
    let mut owner = vec![None; n];
    let mut cls = vec![CellOwnershipClass::Unresolved; n];
    let mut state = vec![0u8; n]; // 0=unknown, 1=visiting, 2=resolved

    for start in 0..n {
        if state[start] == 2 {
            continue;
        }
        let mut path = Vec::new();
        let mut cur = Some(start);
        let mut term_owner: Option<u32> = None;
        let mut term_cls = CellOwnershipClass::Unresolved;

        while let Some(u) = cur {
            if state[u] == 2 {
                term_owner = owner[u];
                term_cls = cls[u];
                break;
            }
            if state[u] == 1 {
                term_owner = None;
                term_cls = CellOwnershipClass::Ambiguous;
                break;
            }
            state[u] = 1;
            path.push(u);

            if !valid_mask.data[u] {
                term_owner = None;
                term_cls = CellOwnershipClass::Nodata;
                break;
            }
            if ocean_mask.is_some_and(|om| om.data[u]) {
                term_owner = None;
                term_cls = CellOwnershipClass::Ocean;
                break;
            }
            if let Some(rid) = reach_seed.data[u] {
                term_owner = Some(rid);
                term_cls = CellOwnershipClass::Confirmed;
                break;
            }
            match flow.downstream_index.data[u] {
                Some(ds) => cur = Some(ds),
                None => {
                    let r = u / cols;
                    let c = u % cols;
                    let on_edge = r == 0 || r + 1 == rows || c == 0 || c + 1 == cols;
                    term_owner = None;
                    term_cls = if on_edge {
                        CellOwnershipClass::ExternalDomain
                    } else {
                        CellOwnershipClass::Unresolved
                    };
                    break;
                }
            }
        }

        for u in path {
            owner[u] = term_owner;
            cls[u] = term_cls;
            state[u] = 2;
        }
    }

    OwnershipResult {
        owner_reach: TerrainRaster {
            rows,
            cols,
            bounds: valid_mask.bounds,
            data: owner,
        },
        class: TerrainRaster {
            rows,
            cols,
            bounds: valid_mask.bounds,
            data: cls,
        },
    }
}
