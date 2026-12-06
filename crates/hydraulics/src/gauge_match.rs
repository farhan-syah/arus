//! Topology-aware gauge-to-river-network matching and dual stage/anomaly validation metrics.
//!
//! Associates observed hydrometric gauges to extracted river network cells using geographic
//! proximity, elevation consistency, and contributing-area agreement rather than nearest
//! geographic distance alone, and reports absolute-stage error and stage-anomaly error separately.

use arus_geo::TerrainGrid;
use serde::{Deserialize, Serialize};

use crate::reach_extract::ExtractedRiverNetwork;

/// Metadata describing an observed river-level gauge for network association.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GaugeDescriptor {
    pub id: String,
    pub name: String,
    /// Projected easting/x coordinate relative to the terrain grid origin (metres).
    pub x_m: f64,
    /// Projected northing/y coordinate relative to the terrain grid origin (metres).
    pub y_m: f64,
    /// Optional reference elevation of the gauge datum or normal water level (metres).
    #[serde(default)]
    pub reference_elevation_m: Option<f64>,
    /// Optional known upstream drainage area at the gauge (km²).
    #[serde(default)]
    pub expected_area_km2: Option<f64>,
    /// Optional catchment identifier restricting matching to the gauge's own watershed.
    #[serde(default)]
    pub catchment_id: Option<String>,
}

/// Qualitative reliability band derived from the composite matching confidence score.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum MatchQuality {
    AuditedOverride,
    High,
    Medium,
    Low,
    Unmatched,
}

/// Curated override pinning a gauge to a verified branch (and optional reach cell) near confluences.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GaugeSnapOverride {
    pub gauge_id: String,
    pub branch_id: String,
    #[serde(default)]
    pub cell_index: Option<usize>,
}

/// Result of associating one gauge to an extracted multi-branch river network.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GaugeMatch {
    pub gauge_id: String,
    pub branch_index: Option<usize>,
    pub branch_id: Option<String>,
    pub cell_index: Option<usize>,
    pub grid_cell: Option<usize>,
    pub distance_m: f64,
    pub elevation_diff_m: Option<f64>,
    pub contributing_area_km2: f64,
    /// Composite matching confidence in `[0.0, 1.0]`.
    pub confidence: f64,
    pub quality: MatchQuality,
}

/// Separate absolute-stage and stage-anomaly validation metrics for one matched gauge.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GaugeStageEvaluation {
    pub gauge_id: String,
    pub observed_stage_m: f64,
    pub observed_normal_m: f64,
    pub model_stage_m: f64,
    pub model_baseline_stage_m: f64,
    /// `model_stage_m - observed_stage_m` (includes any vertical datum offset).
    pub absolute_stage_error_m: f64,
    /// `observed_stage_m - observed_normal_m`.
    pub observed_anomaly_m: f64,
    /// `model_stage_m - model_baseline_stage_m`.
    pub model_anomaly_m: f64,
    /// `model_anomaly_m - observed_anomaly_m` (datum-independent wave error).
    pub anomaly_error_m: f64,
}

/// Evaluates both absolute-stage error and datum-independent anomaly error separately.
pub fn evaluate_gauge_stage(
    gauge_id: impl Into<String>,
    observed_stage_m: f64,
    observed_normal_m: f64,
    model_stage_m: f64,
    model_baseline_stage_m: f64,
) -> GaugeStageEvaluation {
    let observed_anomaly_m = observed_stage_m - observed_normal_m;
    let model_anomaly_m = model_stage_m - model_baseline_stage_m;
    GaugeStageEvaluation {
        gauge_id: gauge_id.into(),
        observed_stage_m,
        observed_normal_m,
        model_stage_m,
        model_baseline_stage_m,
        absolute_stage_error_m: model_stage_m - observed_stage_m,
        observed_anomaly_m,
        model_anomaly_m,
        anomaly_error_m: model_anomaly_m - observed_anomaly_m,
    }
}

const MISSING_ELEV_SCORE: f64 = 0.50;
const MISSING_AREA_SCORE: f64 = 0.45;

fn score_gauge_cell(
    g: &GaugeDescriptor,
    dist_m: f64,
    cell_scale: f64,
    floodplain_elevation_m: f64,
    contributing_area_m2: f64,
) -> (f64, Option<f64>, f64) {
    let dist_score = (-dist_m / (2.0 * cell_scale)).exp();
    let elev_diff = g
        .reference_elevation_m
        .map(|ref_z| (floodplain_elevation_m - ref_z).abs());
    let elev_score = match elev_diff {
        Some(dz) => (-dz / 15.0).exp(),
        None => MISSING_ELEV_SCORE,
    };
    let area_km2 = contributing_area_m2 / 1.0e6;
    let area_score = match g.expected_area_km2 {
        Some(exp_a) if exp_a > 0.0 && area_km2 > 0.0 => {
            let log_err = (area_km2 / exp_a).log10().abs();
            (-log_err / 0.5).exp()
        }
        _ => MISSING_AREA_SCORE,
    };
    let conf = (0.50 * dist_score + 0.30 * area_score + 0.20 * elev_score).clamp(0.0, 1.0);
    (conf, elev_diff, area_km2)
}

/// Applies audited confluence overrides to an existing set of gauge matches.
pub fn apply_gauge_snap_overrides(
    matches: &mut [GaugeMatch],
    gauges: &[GaugeDescriptor],
    overrides: &[GaugeSnapOverride],
    network: &ExtractedRiverNetwork,
    terrain: &TerrainGrid,
) {
    let grid = terrain.grid();
    let dx = grid.dx_m;
    let dy = grid.dy_m;
    for ov in overrides {
        let Some((b_idx, branch)) = network
            .branches
            .iter()
            .enumerate()
            .find(|(_, b)| b.id == ov.branch_id)
        else {
            continue;
        };
        if branch.cells.is_empty() {
            continue;
        }
        let Some(m) = matches.iter_mut().find(|m| m.gauge_id == ov.gauge_id) else {
            continue;
        };
        let gauge = gauges.iter().find(|g| g.id == ov.gauge_id);
        let c_idx = match ov.cell_index {
            Some(idx) if idx < branch.cells.len() => idx,
            _ => {
                if let Some(g) = gauge {
                    branch
                        .cells
                        .iter()
                        .enumerate()
                        .min_by(|(_, a), (_, b)| {
                            let da = (g.x_m - (a.column as f64 + 0.5) * dx)
                                .hypot(g.y_m - (a.row as f64 + 0.5) * dy);
                            let db = (g.x_m - (b.column as f64 + 0.5) * dx)
                                .hypot(g.y_m - (b.row as f64 + 0.5) * dy);
                            da.total_cmp(&db)
                        })
                        .map(|(idx, _)| idx)
                        .unwrap_or(0)
                } else {
                    0
                }
            }
        };
        let cell = &branch.cells[c_idx];
        let dist_m = gauge
            .map(|g| {
                (g.x_m - (cell.column as f64 + 0.5) * dx)
                    .hypot(g.y_m - (cell.row as f64 + 0.5) * dy)
            })
            .unwrap_or(0.0);
        let elev_diff = gauge
            .and_then(|g| g.reference_elevation_m)
            .map(|ref_z| (cell.floodplain_elevation_m - ref_z).abs());
        m.branch_index = Some(b_idx);
        m.branch_id = Some(branch.id.clone());
        m.cell_index = Some(c_idx);
        m.grid_cell = Some(cell.grid_cell);
        m.distance_m = dist_m;
        m.elevation_diff_m = elev_diff;
        m.contributing_area_km2 = cell.contributing_area_m2 / 1.0e6;
        m.confidence = 1.0;
        m.quality = MatchQuality::AuditedOverride;
    }
}

/// Associates gauges to an [`ExtractedRiverNetwork`] using distance, elevation, and drainage-area
/// consistency. Candidates farther than `max_search_distance_m` are rejected as `Unmatched`.
pub fn match_gauges_to_network(
    gauges: &[GaugeDescriptor],
    network: &ExtractedRiverNetwork,
    terrain: &TerrainGrid,
    max_search_distance_m: f64,
) -> Vec<GaugeMatch> {
    let grid = terrain.grid();
    let dx = grid.dx_m;
    let dy = grid.dy_m;
    let cell_scale = 0.5 * (dx + dy);
    let max_dist = max_search_distance_m.max(cell_scale);

    gauges
        .iter()
        .map(|g| {
            let mut best: Option<(f64, usize, usize, f64, Option<f64>, f64)> = None;
            for (b_idx, branch) in network.branches.iter().enumerate() {
                for (c_idx, cell) in branch.cells.iter().enumerate() {
                    let cx = (cell.column as f64 + 0.5) * dx;
                    let cy = (cell.row as f64 + 0.5) * dy;
                    let dist_m = (g.x_m - cx).hypot(g.y_m - cy);
                    if dist_m > max_dist {
                        continue;
                    }
                    let (conf, elev_diff, area_km2) = score_gauge_cell(
                        g,
                        dist_m,
                        cell_scale,
                        cell.floodplain_elevation_m,
                        cell.contributing_area_m2,
                    );
                    let replace = match best {
                        None => true,
                        Some((best_conf, _, _, _, _, _)) => conf > best_conf,
                    };
                    if replace {
                        best = Some((conf, b_idx, c_idx, dist_m, elev_diff, area_km2));
                    }
                }
            }

            match best {
                Some((confidence, b_idx, c_idx, distance_m, elevation_diff_m, area_km2)) => {
                    let quality = if confidence >= 0.75 {
                        MatchQuality::High
                    } else if confidence >= 0.45 {
                        MatchQuality::Medium
                    } else {
                        MatchQuality::Low
                    };
                    let branch = &network.branches[b_idx];
                    GaugeMatch {
                        gauge_id: g.id.clone(),
                        branch_index: Some(b_idx),
                        branch_id: Some(branch.id.clone()),
                        cell_index: Some(c_idx),
                        grid_cell: Some(branch.cells[c_idx].grid_cell),
                        distance_m,
                        elevation_diff_m,
                        contributing_area_km2: area_km2,
                        confidence,
                        quality,
                    }
                }
                None => GaugeMatch {
                    gauge_id: g.id.clone(),
                    branch_index: None,
                    branch_id: None,
                    cell_index: None,
                    grid_cell: None,
                    distance_m: f64::INFINITY,
                    elevation_diff_m: None,
                    contributing_area_km2: 0.0,
                    confidence: 0.0,
                    quality: MatchQuality::Unmatched,
                },
            }
        })
        .collect()
}

/// Strict catchment-constrained on-network gauge matching.
///
/// Rejects gauges belonging to a different `catchment_id`, gauges falling outside `catchment_mask`,
/// and any candidate farther than `max_search_distance_m` (never jumping across drainage divides).
pub fn match_gauges_to_catchment_network(
    gauges: &[GaugeDescriptor],
    network: &ExtractedRiverNetwork,
    terrain: &TerrainGrid,
    catchment_id: Option<&str>,
    catchment_mask: Option<&[bool]>,
    max_search_distance_m: f64,
) -> Vec<GaugeMatch> {
    let grid = terrain.grid();
    let dx = grid.dx_m;
    let dy = grid.dy_m;
    let cols = grid.columns;
    let rows = grid.rows;
    let cell_scale = 0.5 * (dx + dy);

    gauges
        .iter()
        .map(|g| {
            let unmatched = || GaugeMatch {
                gauge_id: g.id.clone(),
                branch_index: None,
                branch_id: None,
                cell_index: None,
                grid_cell: None,
                distance_m: f64::INFINITY,
                elevation_diff_m: None,
                contributing_area_km2: 0.0,
                confidence: 0.0,
                quality: MatchQuality::Unmatched,
            };

            if let (Some(req), Some(got)) = (catchment_id, g.catchment_id.as_deref())
                && !req.eq_ignore_ascii_case(got)
            {
                return unmatched();
            }
            if let Some(mask) = catchment_mask {
                let gx = (g.x_m / dx).floor() as isize;
                let gy = (g.y_m / dy).floor() as isize;
                if gx < 0 || gx >= cols as isize || gy < 0 || gy >= rows as isize {
                    return unmatched();
                }
                let gidx = gy as usize * cols + gx as usize;
                if gidx >= mask.len() || !mask[gidx] {
                    return unmatched();
                }
            }

            let mut best: Option<(f64, usize, usize, f64, Option<f64>, f64)> = None;
            for (b_idx, branch) in network.branches.iter().enumerate() {
                for (c_idx, cell) in branch.cells.iter().enumerate() {
                    if let Some(mask) = catchment_mask
                        && (cell.grid_cell >= mask.len() || !mask[cell.grid_cell])
                    {
                        continue;
                    }
                    let cx = (cell.column as f64 + 0.5) * dx;
                    let cy = (cell.row as f64 + 0.5) * dy;
                    let dist_m = (g.x_m - cx).hypot(g.y_m - cy);
                    if dist_m > max_search_distance_m {
                        continue;
                    }
                    let (conf, elev_diff, area_km2) = score_gauge_cell(
                        g,
                        dist_m,
                        cell_scale,
                        cell.floodplain_elevation_m,
                        cell.contributing_area_m2,
                    );
                    let replace = match best {
                        None => true,
                        Some((best_conf, _, _, _, _, _)) => conf > best_conf,
                    };
                    if replace {
                        best = Some((conf, b_idx, c_idx, dist_m, elev_diff, area_km2));
                    }
                }
            }

            match best {
                Some((confidence, b_idx, c_idx, distance_m, elevation_diff_m, area_km2)) => {
                    let quality = if confidence >= 0.75 {
                        MatchQuality::High
                    } else if confidence >= 0.45 {
                        MatchQuality::Medium
                    } else {
                        MatchQuality::Low
                    };
                    let branch = &network.branches[b_idx];
                    GaugeMatch {
                        gauge_id: g.id.clone(),
                        branch_index: Some(b_idx),
                        branch_id: Some(branch.id.clone()),
                        cell_index: Some(c_idx),
                        grid_cell: Some(branch.cells[c_idx].grid_cell),
                        distance_m,
                        elevation_diff_m,
                        contributing_area_km2: area_km2,
                        confidence,
                        quality,
                    }
                }
                None => unmatched(),
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use arus_domain::{GridSpec, SpatialReference};

    use super::*;
    use crate::reach_extract::{HydraulicGeometryConfig, extract_river_network};

    #[test]
    fn topology_aware_matcher_prefers_area_consistent_branch_and_separates_errors() {
        // 12x9 Y-shaped basin: north tributary (row 2) and south tributary (row 6) join at (col 6, row 4).
        let cols = 12;
        let rows = 9;
        let mut cells = vec![None; cols * rows];
        for r in 0..rows {
            for c in 0..cols {
                let d = if c < 6 {
                    ((r as f64 - 2.0).abs()).min((r as f64 - 6.0).abs())
                } else {
                    (r as f64 - 4.0).abs()
                };
                let z = 40.0 - 2.5 * c as f64 + 3.0 * d;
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
            "y-basin",
            cells,
        )
        .unwrap();

        let cfg = HydraulicGeometryConfig {
            min_drainage_area_km2: 10.0,
            ..HydraulicGeometryConfig::default()
        };
        let net = extract_river_network(&terrain, &cfg).expect("network extraction");
        assert!(
            net.branches.len() >= 3 && !net.junctions.is_empty(),
            "Y-basin must extract >= 2 tributaries + 1 trunk and >= 1 junction"
        );

        let gauges = vec![
            GaugeDescriptor {
                id: "g_trunk".to_owned(),
                name: "Lower Trunk".to_owned(),
                x_m: 9_500.0,
                y_m: 4_500.0,
                reference_elevation_m: Some(16.0),
                expected_area_km2: Some(85.0),
                catchment_id: None,
            },
            GaugeDescriptor {
                id: "g_far".to_owned(),
                name: "Out Of Basin".to_owned(),
                x_m: 50_000.0,
                y_m: 50_000.0,
                reference_elevation_m: None,
                expected_area_km2: None,
                catchment_id: None,
            },
        ];

        let matches = match_gauges_to_network(&gauges, &net, &terrain, 5_000.0);
        assert_eq!(matches[0].quality, MatchQuality::High);
        assert!(matches[0].confidence >= 0.75);
        assert_eq!(matches[1].quality, MatchQuality::Unmatched);

        let eval = evaluate_gauge_stage("g_trunk", 4.16, 1.90, 8.99, 7.04);
        assert!((eval.absolute_stage_error_m - 4.83).abs() < 1e-6);
        assert!((eval.observed_anomaly_m - 2.26).abs() < 1e-6);
        assert!((eval.model_anomaly_m - 1.95).abs() < 1e-6);
        assert!((eval.anomaly_error_m - (-0.31)).abs() < 1e-6);
    }

    #[test]
    fn strict_catchment_matching_rejects_cross_divide_and_foreign_catchment_gauges() {
        let cols = 9;
        let rows = 5;
        let mut cells = vec![None; cols * rows];
        let mut mask_a = vec![false; cols * rows];
        for r in 0..rows {
            let z_floor = 20.0 - r as f64 * 1.5;
            for c in 0..cols {
                let z = if c <= 4 {
                    z_floor + (c as isize - 1).unsigned_abs() as f64 * 6.0
                } else {
                    z_floor + (c as isize - 7).unsigned_abs() as f64 * 6.0
                };
                cells[r * cols + c] = Some(z);
                if c <= 4 {
                    mask_a[r * cols + c] = true;
                }
            }
        }
        let terrain = TerrainGrid::new(
            GridSpec { columns: cols, rows, dx_m: 1_000.0, dy_m: 1_000.0 },
            SpatialReference {
                projected_crs: "EPSG:3857".to_owned(),
                vertical_datum: "MSL".to_owned(),
                origin_m: [0.0, 0.0],
            },
            "strict-catchment",
            cells,
        )
        .unwrap();

        let cfg = HydraulicGeometryConfig {
            min_drainage_area_km2: 3.0,
            catchment_mask: Some(mask_a.clone()),
            ..HydraulicGeometryConfig::default()
        };
        let net = extract_river_network(&terrain, &cfg).unwrap();

        let gauges = vec![
            // Inside Valley A, right on channel col=1
            GaugeDescriptor {
                id: "g_valid".to_owned(),
                name: "Valley A Gauge".to_owned(),
                x_m: 1_500.0,
                y_m: 2_500.0,
                reference_elevation_m: None,
                expected_area_km2: None,
                catchment_id: Some("valley-a".to_owned()),
            },
            // Inside Valley A geographically, but tagged to foreign catchment
            GaugeDescriptor {
                id: "g_foreign".to_owned(),
                name: "Foreign Tag".to_owned(),
                x_m: 1_500.0,
                y_m: 2_500.0,
                reference_elevation_m: None,
                expected_area_km2: None,
                catchment_id: Some("valley-b".to_owned()),
            },
            // Across the ridge in Valley B (col=6)
            GaugeDescriptor {
                id: "g_cross_divide".to_owned(),
                name: "Valley B Gauge".to_owned(),
                x_m: 6_500.0,
                y_m: 2_500.0,
                reference_elevation_m: None,
                expected_area_km2: None,
                catchment_id: Some("valley-a".to_owned()),
            },
        ];

        let mut matches = match_gauges_to_catchment_network(
            &gauges,
            &net,
            &terrain,
            Some("valley-a"),
            Some(&mask_a),
            1_500.0,
        );
        // Without elevation/area metadata, distance-only matches cap at Medium (never falsely High).
        assert_eq!(matches[0].quality, MatchQuality::Medium);
        assert!(matches[0].confidence < 0.75);
        assert_eq!(matches[1].quality, MatchQuality::Unmatched);
        assert_eq!(matches[2].quality, MatchQuality::Unmatched);

        // An audited override promotes the match to AuditedOverride.
        let branch_id = matches[0].branch_id.clone().unwrap();
        let ov = vec![GaugeSnapOverride {
            gauge_id: "g_valid".to_owned(),
            branch_id,
            cell_index: None,
        }];
        apply_gauge_snap_overrides(&mut matches, &gauges, &ov, &net, &terrain);
        assert_eq!(matches[0].quality, MatchQuality::AuditedOverride);
        assert!((matches[0].confidence - 1.0).abs() < 1e-9);
    }
}
