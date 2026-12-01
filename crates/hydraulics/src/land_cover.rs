//! Standard 10 m global land-cover classification to 2D urban hydraulic parameter mapping.

use serde::{Deserialize, Serialize};

/// Millimetres per hour to metres per second divisor (`1000 mm/m * 3600 s/hr`).
pub const MM_PER_HR_TO_M_PER_S: f64 = 3_600_000.0;

/// Standard 10 m global land-cover class codes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[repr(u8)]
pub enum LandCoverClass {
    TreeCover = 10,
    Shrubland = 20,
    Grassland = 30,
    Cropland = 40,
    BuiltUp = 50,
    BareSparse = 60,
    SnowIce = 70,
    PermanentWater = 80,
    HerbaceousWetland = 90,
    Mangroves = 95,
    MossLichen = 100,
}

impl LandCoverClass {
    /// Decodes a standard 10 m global land-cover integer class code.
    #[must_use]
    pub const fn from_code(code: u8) -> Option<Self> {
        match code {
            10 => Some(Self::TreeCover),
            20 => Some(Self::Shrubland),
            30 => Some(Self::Grassland),
            40 => Some(Self::Cropland),
            50 => Some(Self::BuiltUp),
            60 => Some(Self::BareSparse),
            70 => Some(Self::SnowIce),
            80 => Some(Self::PermanentWater),
            90 => Some(Self::HerbaceousWetland),
            95 => Some(Self::Mangroves),
            100 => Some(Self::MossLichen),
            _ => None,
        }
    }

    /// Returns the numeric class code.
    #[must_use]
    pub const fn code(self) -> u8 {
        self as u8
    }
}

/// Per-cell 2D urban hydraulic parameters derived from land-cover classes.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UrbanHydraulicsGrid {
    /// Per-cell Manning roughness coefficient `n` (`s / m^(1/3)`).
    pub manning_n: Vec<f64>,
    /// Per-cell saturated hydraulic conductivity `Ks` (`m/s`). Zero marks impervious cells.
    pub ks_m_per_s: Vec<f64>,
    /// Per-cell subsurface storm-drainage intake capacity (`m/s`).
    pub drainage_capacity_m_per_s: Vec<f64>,
}

/// Maps row-major 10 m land-cover class codes into per-cell Manning roughness, saturated
/// hydraulic conductivity, and urban storm-drainage sink capacity (all in SI units).
#[must_use]
pub fn derive_urban_hydraulics(classes: &[u8], urban_drain_mm_hr: f64) -> UrbanHydraulicsGrid {
    let n = classes.len();
    let mut manning_n = Vec::with_capacity(n);
    let mut ks_m_per_s = Vec::with_capacity(n);
    let mut drainage_capacity_m_per_s = Vec::with_capacity(n);

    let urban_drain_m_per_s = if urban_drain_mm_hr.is_finite() && urban_drain_mm_hr > 0.0 {
        urban_drain_mm_hr / MM_PER_HR_TO_M_PER_S
    } else {
        0.0
    };

    for &code in classes {
        let (roughness, ks, drain) = match LandCoverClass::from_code(code) {
            Some(LandCoverClass::BuiltUp) => (0.025, 0.0, urban_drain_m_per_s),
            Some(LandCoverClass::PermanentWater) => (0.030, 0.0, 0.0),
            Some(LandCoverClass::BareSparse) => (0.035, 3.0e-6, 0.0),
            Some(
                LandCoverClass::Shrubland | LandCoverClass::Grassland | LandCoverClass::Cropland,
            ) => (0.045, 6.0e-6, 0.0),
            Some(LandCoverClass::HerbaceousWetland | LandCoverClass::Mangroves) => {
                (0.070, 2.0e-6, 0.0)
            }
            Some(LandCoverClass::TreeCover) => (0.100, 1.2e-5, 0.0),
            Some(LandCoverClass::SnowIce | LandCoverClass::MossLichen) | None => {
                (0.045, 5.0e-6, 0.0)
            }
        };
        manning_n.push(roughness);
        ks_m_per_s.push(ks);
        drainage_capacity_m_per_s.push(drain);
    }

    UrbanHydraulicsGrid {
        manning_n,
        ks_m_per_s,
        drainage_capacity_m_per_s,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn derives_exact_si_parameters_and_imperviousness() {
        let classes = [10, 20, 30, 40, 50, 60, 70, 80, 90, 95, 100, 0];
        let drain_mm_hr = 36.0;
        let grid = derive_urban_hydraulics(&classes, drain_mm_hr);

        assert_eq!(grid.manning_n.len(), classes.len());
        assert_eq!(grid.ks_m_per_s.len(), classes.len());
        assert_eq!(grid.drainage_capacity_m_per_s.len(), classes.len());

        // Built-up (index 4): n=0.025, impervious (ks=0), drain=36 mm/hr = 1e-5 m/s.
        assert_eq!(grid.manning_n[4], 0.025);
        assert_eq!(grid.ks_m_per_s[4], 0.0);
        assert!((grid.drainage_capacity_m_per_s[4] - 1.0e-5).abs() < 1e-15);

        // Permanent water (index 7): n=0.030, impervious (ks=0), no urban drain.
        assert_eq!(grid.manning_n[7], 0.030);
        assert_eq!(grid.ks_m_per_s[7], 0.0);
        assert_eq!(grid.drainage_capacity_m_per_s[7], 0.0);

        // Forest (index 0): n=0.100, ks=1.2e-5, no urban drain.
        assert_eq!(grid.manning_n[0], 0.100);
        assert_eq!(grid.ks_m_per_s[0], 1.2e-5);
        assert_eq!(grid.drainage_capacity_m_per_s[0], 0.0);

        // Shrub/grass/crop (indices 1, 2, 3): n=0.045, ks=6.0e-6.
        for idx in [1, 2, 3] {
            assert_eq!(grid.manning_n[idx], 0.045);
            assert_eq!(grid.ks_m_per_s[idx], 6.0e-6);
            assert_eq!(grid.drainage_capacity_m_per_s[idx], 0.0);
        }

        // Bare/sparse (index 5): n=0.035, ks=3.0e-6.
        assert_eq!(grid.manning_n[5], 0.035);
        assert_eq!(grid.ks_m_per_s[5], 3.0e-6);
        assert_eq!(grid.drainage_capacity_m_per_s[5], 0.0);

        // Wetland/mangroves (indices 8, 9): n=0.070, ks=2.0e-6.
        for idx in [8, 9] {
            assert_eq!(grid.manning_n[idx], 0.070);
            assert_eq!(grid.ks_m_per_s[idx], 2.0e-6);
            assert_eq!(grid.drainage_capacity_m_per_s[idx], 0.0);
        }

        // Default/unknown (indices 6, 10, 11): n=0.045, ks=5.0e-6.
        for idx in [6, 10, 11] {
            assert_eq!(grid.manning_n[idx], 0.045);
            assert_eq!(grid.ks_m_per_s[idx], 5.0e-6);
            assert_eq!(grid.drainage_capacity_m_per_s[idx], 0.0);
        }
    }

    #[test]
    fn clamps_negative_and_non_finite_drain_capacity_to_zero() {
        for bad in [-10.0, 0.0, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let grid = derive_urban_hydraulics(&[50], bad);
            assert_eq!(grid.drainage_capacity_m_per_s[0], 0.0);
        }
    }
}
