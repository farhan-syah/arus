# Terrain Architecture

This document defines the Rust module layout for extracting deterministic DEM-based catchment ownership from Python into `arus-hydraulics`.

## Module Layout

Each stage lives in its own module with explicit typed inputs and outputs.

| Module | Responsibility | Primary Output |
|---|---|---|
| `terrain::grid` | Projected metric raster storage, nodata masking, affine transforms | `TerrainRaster<T>` |
| `terrain::conditioning` | Priority-Flood depression filling and flat-surface resolution | Conditioned elevation grid |
| `terrain::flow` | D8 steepest-descent direction assignment and deterministic tie-breaking | Direction code grid (`0..=7`) |
| `terrain::accumulation` | Topological upstream cell accumulation | Contributing area grid (`m2`) |
| `terrain::ownership` | Downstream trace to first canonical reach; explicit cell classification | `OwnershipRaster` |
| `terrain::partition` | Divide enforcement, multi-basin merge, upstream area rollup | Reach ownership table |
| `terrain::polygonize` | Raster-to-polygon dissolve with exterior and hole rings | GeoJSON / MVT polygons |
| `terrain::intersection` | Exact rectangular `terrain_cell ∩ weather_pixel` area weights | `CatchmentRainOperator` CSR |
| `terrain::validation` | Closure checks, ridge separation, revision compatibility | `TerrainValidationReport` |

## Cell Classification

Every cell receives one explicit status value:

- `confirmed`: traces downstream to one canonical reach inside the active domain.
- `ambiguous`: tied downstream path across competing reaches or flat saddles.
- `ocean`: intersects the connected marine mask seeded from verified coastline geometry.
- `nodata`: missing source elevation tile or invalid sentinel.
- `external_domain`: exits the model domain without intersecting a canonical reach.
- `unresolved`: terminates inside an inland depression with no verified outlet evidence.

Zero-area reaches never inherit synthetic elevation-derived area or ownership labels.

## Conservation Invariants

1. Single-source closure: dissolved polygon area, raster cell area, and CSR catchment area match within projection tolerance.
2. Conservative intersection: boundary cells split proportionally across overlapping weather pixels; area outside the weather domain accumulates in `outside_domain_area_km2` and never clamps to edge pixels.
3. Missing weather exclusion: `NaN`, non-finite, and negative sentinel pixels are excluded from both numerator and denominator.
4. Order invariance: tie-breaking depends only on physical slope, distance, and canonical reach ID.
5. Revision binding: CSR operators carry `atlas_revision`, `graph_revision`, and `terrain_revision`; runtime loaders reject mismatched revisions and emit explicit fallback provenance.

## Differential Migration Strategy

Keep the existing Python pipeline as a differential reference while porting modules one stage at a time:

1. Port `grid`, `conditioning`, and `flow` first; compare conditioned elevations and D8 direction codes cell-by-cell on synthetic ridges and real pilot subdomains.
2. Port `accumulation` and `ownership`; verify identical reach owner masks and zero cross-divide changes under input order shuffling.
3. Port `intersection`; verify exact equality on uniform, linear-gradient, shifted-origin, partial-overlap, and out-of-domain synthetic test grids.
4. Port `polygonize` and `validation`; verify three-way area closure and MVT 2.1 ring winding with an independent decoder.
5. Switch production artifact generation to the Rust binary only after all differential checks pass within machine or projection tolerance.
