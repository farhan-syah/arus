//! Typed terrain raster storage and spherical cell-area helpers.

/// WGS84 geographic bounding box `[min_lon, min_lat, max_lon, max_lat]`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TerrainBounds {
    pub min_lon: f64,
    pub min_lat: f64,
    pub max_lon: f64,
    pub max_lat: f64,
}

impl TerrainBounds {
    pub fn dx_deg(&self, cols: usize) -> f64 {
        (self.max_lon - self.min_lon) / cols.max(1) as f64
    }

    pub fn dy_deg(&self, rows: usize) -> f64 {
        (self.max_lat - self.min_lat) / rows.max(1) as f64
    }

    /// Returns the `[west, south, east, north]` bounds of a north-to-south cell `(row, col)`.
    pub fn cell_bbox(&self, rows: usize, cols: usize, row: usize, col: usize) -> [f64; 4] {
        let dx = self.dx_deg(cols);
        let dy = self.dy_deg(rows);
        let w = self.min_lon + col as f64 * dx;
        let e = w + dx;
        let n = self.max_lat - row as f64 * dy;
        let s = n - dy;
        [w, s, e, n]
    }
}

/// Row-major (`north_to_south`) raster grid with explicit dimensions and bounds.
#[derive(Debug, Clone, PartialEq)]
pub struct TerrainRaster<T> {
    pub rows: usize,
    pub cols: usize,
    pub bounds: TerrainBounds,
    pub data: Vec<T>,
}

impl<T: Clone> TerrainRaster<T> {
    pub fn new_filled(rows: usize, cols: usize, bounds: TerrainBounds, value: T) -> Self {
        Self {
            rows,
            cols,
            bounds,
            data: vec![value; rows * cols],
        }
    }

    #[inline]
    pub fn idx(&self, row: usize, col: usize) -> usize {
        row * self.cols + col
    }

    #[inline]
    pub fn get(&self, row: usize, col: usize) -> &T {
        &self.data[self.idx(row, col)]
    }

    #[inline]
    pub fn set(&mut self, row: usize, col: usize, value: T) {
        let i = self.idx(row, col);
        self.data[i] = value;
    }
}

/// Exact spherical strip area (`m²`) of a geographic rectangle `[west, south, east, north]`.
pub fn spherical_cell_area_m2(west: f64, south: f64, east: f64, north: f64) -> f64 {
    const EARTH_R_M: f64 = 6_371_008.8;
    let dlon = (east - west).max(0.0).to_radians();
    let s = south.clamp(-90.0, 90.0).to_radians();
    let n = north.clamp(-90.0, 90.0).to_radians();
    let dsin = (n.sin() - s.sin()).max(0.0);
    EARTH_R_M * EARTH_R_M * dlon * dsin
}
