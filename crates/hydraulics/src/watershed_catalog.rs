//! Provider-agnostic watershed catalog schema, topographic polygon masking, and parallel batch runner.
//!
//! Replaces coarse rectangular regional boxes with real topographic catchments bounded by
//! drainage divides and executes independent catchment simulations in parallel across CPU cores.

use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

use arus_model_api::{ModelError, Result};
use serde::{Deserialize, Serialize};

use crate::river_network::{RiverNetworkSpec, run_river_network};

/// One real topographic catchment entry in a [`WatershedCatalog`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CatchmentSpec {
    pub id: String,
    pub name: String,
    /// Bounding box `[min_lon, min_lat, max_lon, max_lat]` in WGS84 degrees.
    pub wgs84_bounds: [f64; 4],
    /// Optional closed or open exterior ring of `[lon, lat]` vertices defining the drainage divide.
    /// When empty, all cells within `wgs84_bounds` are active.
    #[serde(default)]
    pub polygon_wgs84: Vec<[f64; 2]>,
    /// Optional explicit outlet coordinates `[lon, lat]` in WGS84 degrees.
    #[serde(default)]
    pub outlet_lon_lat: Option<[f64; 2]>,
    /// Target solver grid dimensions (`~0.5–1.5 km` cells).
    pub solver_rows: usize,
    pub solver_cols: usize,
    /// Target display/HAND grid dimensions (e.g. `256 x 256`).
    pub hand_rows: usize,
    pub hand_cols: usize,
    /// Minimum contributing drainage area in km² to initiate a 1D river branch.
    pub min_drainage_area_km2: f64,
}

/// Collection of topographic catchments for a deployment region.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WatershedCatalog {
    pub schema_version: u32,
    pub catchments: Vec<CatchmentSpec>,
}

/// One job entry for parallel multi-catchment 1D-network execution.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BatchNetworkJob {
    pub id: String,
    pub spec_path: PathBuf,
    pub report_path: PathBuf,
}

/// Execution summary for one catchment inside a parallel batch run.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BatchNetworkResult {
    pub id: String,
    pub ok: bool,
    pub elapsed_s: f64,
    pub error: Option<String>,
}

/// Ray-casting point-in-polygon check for a WGS84 `[lon, lat]` ring.
pub fn point_in_polygon(lon: f64, lat: f64, ring: &[[f64; 2]]) -> bool {
    let n = ring.len();
    if n < 3 {
        return true;
    }
    let mut inside = false;
    let mut j = n - 1;
    for i in 0..n {
        let (xi, yi) = (ring[i][0], ring[i][1]);
        let (xj, yj) = (ring[j][0], ring[j][1]);
        let intersects = ((yi > lat) != (yj > lat))
            && (lon < (xj - xi) * (lat - yi) / ((yj - yi) + 1.0e-18) + xi);
        if intersects {
            inside = !inside;
        }
        j = i;
    }
    inside
}

/// Builds a row-major topographic catchment inclusion mask (`len == rows * cols`) from a WGS84
/// bounding box and exterior polygon ring. An empty polygon enables every cell in the bounding box.
pub fn build_catchment_mask(
    bounds: [f64; 4],
    rows: usize,
    cols: usize,
    polygon: &[[f64; 2]],
) -> Result<Vec<bool>> {
    let [min_lon, min_lat, max_lon, max_lat] = bounds;
    if rows == 0 || cols == 0 || max_lon <= min_lon || max_lat <= min_lat {
        return Err(ModelError::InvalidInput(
            "invalid catchment grid dimensions or wgs84_bounds".to_owned(),
        ));
    }
    if polygon.len() < 3 {
        return Ok(vec![true; rows * cols]);
    }
    let mut mask = vec![false; rows * cols];
    let dlon = (max_lon - min_lon) / cols as f64;
    let dlat = (max_lat - min_lat) / rows as f64;
    for r in 0..rows {
        let lat = max_lat - (r as f64 + 0.5) * dlat;
        for c in 0..cols {
            let lon = min_lon + (c as f64 + 0.5) * dlon;
            mask[r * cols + c] = point_in_polygon(lon, lat, polygon);
        }
    }
    Ok(mask)
}

/// Executes independent catchment [`RiverNetworkSpec`] jobs in parallel across up to `max_workers`
/// OS threads using `std::thread::scope`.
pub fn run_network_batch_parallel(
    jobs: &[BatchNetworkJob],
    max_workers: usize,
) -> Vec<BatchNetworkResult> {
    if jobs.is_empty() {
        return Vec::new();
    }
    let workers = max_workers.max(1).min(jobs.len());
    let next_idx = AtomicUsize::new(0);
    let results: Vec<std::sync::Mutex<Option<BatchNetworkResult>>> =
        (0..jobs.len()).map(|_| std::sync::Mutex::new(None)).collect();

    std::thread::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|| {
                loop {
                    let idx = next_idx.fetch_add(1, Ordering::Relaxed);
                    if idx >= jobs.len() {
                        break;
                    }
                    let job = &jobs[idx];
                    let t0 = Instant::now();
                    let outcome = (|| -> std::result::Result<(), String> {
                        let raw = std::fs::read_to_string(&job.spec_path)
                            .map_err(|e| format!("read spec failed: {e}"))?;
                        let spec: RiverNetworkSpec = serde_json::from_str(&raw)
                            .map_err(|e| format!("parse spec failed: {e}"))?;
                        let report = run_river_network(&spec)
                            .map_err(|e| format!("solver failed: {e}"))?;
                        let encoded = serde_json::to_string(&report)
                            .map_err(|e| format!("encode report failed: {e}"))?;
                        std::fs::write(&job.report_path, encoded)
                            .map_err(|e| format!("write report failed: {e}"))?;
                        Ok(())
                    })();
                    let res = match outcome {
                        Ok(()) => BatchNetworkResult {
                            id: job.id.clone(),
                            ok: true,
                            elapsed_s: t0.elapsed().as_secs_f64(),
                            error: None,
                        },
                        Err(err) => BatchNetworkResult {
                            id: job.id.clone(),
                            ok: false,
                            elapsed_s: t0.elapsed().as_secs_f64(),
                            error: Some(err),
                        },
                    };
                    if let Ok(mut slot) = results[idx].lock() {
                        *slot = Some(res);
                    }
                }
            });
        }
    });

    results
        .into_iter()
        .enumerate()
        .map(|(i, m)| {
            m.into_inner()
                .ok()
                .flatten()
                .unwrap_or_else(|| BatchNetworkResult {
                    id: jobs[i].id.clone(),
                    ok: false,
                    elapsed_s: 0.0,
                    error: Some("worker slot poisoned".to_owned()),
                })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn polygon_catchment_mask_excludes_cells_outside_divide() {
        let bounds = [100.0, 5.0, 101.0, 6.0];
        // Diagonal triangle covering only the western half (lon + lat <= 106.0)
        let poly = vec![[100.0, 5.0], [100.0, 6.0], [101.0, 5.0]];
        let mask = build_catchment_mask(bounds, 4, 4, &poly).unwrap();
        // Top-left cell (r=0, c=0): lon=100.125, lat=5.875 -> inside or on edge
        assert!(mask[3 * 4 + 0], "south-west cell must be inside triangle");
        assert!(!mask[0 * 4 + 3], "north-east cell must be outside triangle");
    }

    #[test]
    fn watershed_catalog_round_trips_json() {
        let cat = WatershedCatalog {
            schema_version: 1,
            catchments: vec![CatchmentSpec {
                id: "catchment-a".to_owned(),
                name: "Catchment A".to_owned(),
                wgs84_bounds: [100.3, 5.4, 101.1, 6.1],
                polygon_wgs84: vec![[100.3, 5.4], [101.1, 5.4], [101.1, 6.1], [100.3, 6.1]],
                outlet_lon_lat: Some([100.34, 5.58]),
                solver_rows: 48,
                solver_cols: 48,
                hand_rows: 256,
                hand_cols: 256,
                min_drainage_area_km2: 15.0,
            }],
        };
        let s = serde_json::to_string(&cat).unwrap();
        let back: WatershedCatalog = serde_json::from_str(&s).unwrap();
        assert_eq!(cat, back);
    }
}
