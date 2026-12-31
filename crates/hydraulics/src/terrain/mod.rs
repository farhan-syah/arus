//! Generic, deterministic terrain-ownership and rainfall-intersection core.
//!
//! Operates on projected or geographic elevation rasters with explicit nodata masks,
//! keeping raw unconditioned elevation separate from conditioned hydrological surfaces.

pub mod conditioning;
pub mod flow;
pub mod grid;
pub mod intersection;
pub mod ownership;

pub use conditioning::{ConditionedDem, priority_flood_fill};
pub use flow::{D8FlowGrid, compute_d8_flow_and_accumulation};
pub use grid::{TerrainBounds, TerrainRaster, spherical_cell_area_m2};
pub use intersection::{CsrBuildError, ReachBoxIntersection, build_conservative_csr};
pub use ownership::{
    CellOwnershipClass, OwnershipResult, OwnershipTileHalo, assign_first_downstream_owner,
    merge_halo_boundary,
};
