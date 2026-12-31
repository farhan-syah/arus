//! Conservative spherical rectangular box-overlap CSR intersection builder.

use std::collections::BTreeMap;

use super::grid::{TerrainBounds, spherical_cell_area_m2};

/// Error returned when a terrain-to-weather CSR matrix violates area conservation.
#[derive(Debug, Clone, PartialEq)]
pub struct CsrBuildError {
    pub reach_id: u32,
    pub message: String,
}

/// Conservative sparse CSR intersection of owned terrain cells against a weather grid.
#[derive(Debug, Clone, PartialEq)]
pub struct ReachBoxIntersection {
    pub reach_ids: Vec<u32>,
    pub row_offsets: Vec<usize>,
    pub weather_cell_ids: Vec<usize>,
    pub intersection_area_m2: Vec<f64>,
    pub catchment_area_m2: Vec<f64>,
    pub outside_domain_area_m2: Vec<f64>,
}

/// Builds a conservative CSR operator splitting each terrain cell across all overlapping
/// weather pixels via exact spherical rectangle intersection. Never clamps outside cells to edges.
pub fn build_conservative_csr(
    cell_bboxes: &[(u32, [f64; 4])],
    weather_bounds: TerrainBounds,
    weather_cols: usize,
    weather_rows: usize,
    north_to_south: bool,
) -> Result<ReachBoxIntersection, CsrBuildError> {
    let wdx = weather_bounds.dx_deg(weather_cols);
    let wdy = weather_bounds.dy_deg(weather_rows);

    let mut per_reach: BTreeMap<u32, (f64, f64, BTreeMap<usize, f64>)> = BTreeMap::new();
    for &(rid, [cw, cs, ce, cn]) in cell_bboxes {
        let cell_area = spherical_cell_area_m2(cw, cs, ce, cn);
        if cell_area <= 0.0 || !cell_area.is_finite() {
            continue;
        }
        let entry = per_reach
            .entry(rid)
            .or_insert_with(|| (0.0, 0.0, BTreeMap::new()));
        entry.0 += cell_area;

        let ix_w = cw.max(weather_bounds.min_lon);
        let ix_e = ce.min(weather_bounds.max_lon);
        let ix_s = cs.max(weather_bounds.min_lat);
        let ix_n = cn.min(weather_bounds.max_lat);

        if ix_e <= ix_w || ix_n <= ix_s {
            entry.1 += cell_area;
            continue;
        }

        let covered_bbox_area = spherical_cell_area_m2(ix_w, ix_s, ix_e, ix_n);
        entry.1 += (cell_area - covered_bbox_area).max(0.0);

        let c0 = (((ix_w - weather_bounds.min_lon) / wdx).floor() as isize)
            .clamp(0, weather_cols as isize - 1) as usize;
        let c1 = ((((ix_e - weather_bounds.min_lon) / wdx).ceil() as isize) - 1)
            .clamp(0, weather_cols as isize - 1) as usize;

        let (r0, r1) = if north_to_south {
            let ra = (((weather_bounds.max_lat - ix_n) / wdy).floor() as isize)
                .clamp(0, weather_rows as isize - 1) as usize;
            let rb = ((((weather_bounds.max_lat - ix_s) / wdy).ceil() as isize) - 1)
                .clamp(0, weather_rows as isize - 1) as usize;
            (ra, rb)
        } else {
            let ra = (((ix_s - weather_bounds.min_lat) / wdy).floor() as isize)
                .clamp(0, weather_rows as isize - 1) as usize;
            let rb = ((((ix_n - weather_bounds.min_lat) / wdy).ceil() as isize) - 1)
                .clamp(0, weather_rows as isize - 1) as usize;
            (ra, rb)
        };

        for r in r0..=r1 {
            let (ps, pn) = if north_to_south {
                let n = weather_bounds.max_lat - r as f64 * wdy;
                (n - wdy, n)
            } else {
                let s = weather_bounds.min_lat + r as f64 * wdy;
                (s, s + wdy)
            };
            let os = ix_s.max(ps);
            let on = ix_n.min(pn);
            if on <= os {
                continue;
            }
            for c in c0..=c1 {
                let pw = weather_bounds.min_lon + c as f64 * wdx;
                let pe = pw + wdx;
                let ow = ix_w.max(pw);
                let oe = ix_e.min(pe);
                if oe <= ow {
                    continue;
                }
                let a = spherical_cell_area_m2(ow, os, oe, on);
                if a > 0.0 {
                    *entry.2.entry(r * weather_cols + c).or_insert(0.0) += a;
                }
            }
        }
    }

    let mut reach_ids = Vec::with_capacity(per_reach.len());
    let mut row_offsets = Vec::with_capacity(per_reach.len() + 1);
    let mut weather_cell_ids = Vec::new();
    let mut intersection_area_m2 = Vec::new();
    let mut catchment_area_m2 = Vec::with_capacity(per_reach.len());
    let mut outside_domain_area_m2 = Vec::with_capacity(per_reach.len());
    row_offsets.push(0);

    for (rid, (carea, out_area, cells)) in per_reach {
        let csr_sum: f64 = cells.values().sum();
        if carea > 0.0 && ((carea - csr_sum - out_area).abs() / carea) > 1e-5 {
            return Err(CsrBuildError {
                reach_id: rid,
                message: format!(
                    "area closure mismatch: terrain={carea}, csr={csr_sum}, outside={out_area}"
                ),
            });
        }
        reach_ids.push(rid);
        catchment_area_m2.push(carea);
        outside_domain_area_m2.push(out_area);
        for (cid, a) in cells {
            weather_cell_ids.push(cid);
            intersection_area_m2.push(a);
        }
        row_offsets.push(weather_cell_ids.len());
    }

    Ok(ReachBoxIntersection {
        reach_ids,
        row_offsets,
        weather_cell_ids,
        intersection_area_m2,
        catchment_area_m2,
        outside_domain_area_m2,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::terrain::conditioning::priority_flood_fill;
    use crate::terrain::flow::compute_d8_flow_and_accumulation;
    use crate::terrain::grid::TerrainRaster;
    use crate::terrain::ownership::{CellOwnershipClass, assign_first_downstream_owner};

    #[test]
    fn synthetic_ridge_separates_two_parallel_rivers_and_preserves_raw_dem() {
        let bounds = TerrainBounds {
            min_lon: 0.0,
            min_lat: 0.0,
            max_lon: 0.1,
            max_lat: 0.1,
        };
        let rows = 5;
        let cols = 5;
        let mut raw = TerrainRaster::new_filled(rows, cols, bounds, 10.0);
        let valid = TerrainRaster::new_filled(rows, cols, bounds, true);
        let mut seed = TerrainRaster::new_filled(rows, cols, bounds, None);
        // Column 2 is a high ridge (100 m); river 1 drains col 0-1, river 2 drains col 3-4.
        for r in 0..rows {
            raw.set(r, 0, 2.0 + r as f64);
            raw.set(r, 1, 5.0 + r as f64);
            raw.set(r, 2, 100.0);
            raw.set(r, 3, 5.0 + r as f64);
            raw.set(r, 4, 2.0 + r as f64);
        }
        seed.set(0, 0, Some(1));
        seed.set(0, 4, Some(2));

        let cond = priority_flood_fill(&raw, &valid, None, 0.0, 1e-4);
        assert_eq!(cond.raw_elevation_m.get(0, 2), &100.0);
        let flow = compute_d8_flow_and_accumulation(&cond.conditioned_elevation_m, &valid);
        let own = assign_first_downstream_owner(&flow, &valid, None, &seed);

        for r in 0..rows {
            assert_eq!(own.class.get(r, 0), &CellOwnershipClass::Confirmed);
            assert_eq!(own.owner_reach.get(r, 0), &Some(1));
            assert_eq!(own.owner_reach.get(r, 1), &Some(1));
            assert_eq!(own.owner_reach.get(r, 3), &Some(2));
            assert_eq!(own.owner_reach.get(r, 4), &Some(2));
        }
    }

    #[test]
    fn conservative_csr_splits_four_pixels_and_tracks_outside_domain() {
        let wbounds = TerrainBounds {
            min_lon: 0.0,
            min_lat: 0.0,
            max_lon: 2.0,
            max_lat: 2.0,
        };
        let cells = vec![
            (1, [0.5, 0.5, 1.5, 1.5]),   // overlaps all 4 weather pixels
            (2, [10.0, 10.0, 11.0, 11.0]), // completely outside weather grid
        ];
        let csr = build_conservative_csr(&cells, wbounds, 2, 2, true).expect("csr builds");
        assert_eq!(csr.reach_ids, vec![1, 2]);
        assert_eq!(csr.row_offsets[1] - csr.row_offsets[0], 4);
        assert_eq!(csr.outside_domain_area_m2[0], 0.0);
        assert_eq!(csr.row_offsets[2] - csr.row_offsets[1], 0);
        assert!((csr.outside_domain_area_m2[1] - csr.catchment_area_m2[1]).abs() < 1e-6);
    }
}
