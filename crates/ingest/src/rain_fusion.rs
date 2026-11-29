//! Multi-source rainfall fusion combining NWP background grids, radar/satellite QPE,
//! and rain-gauge Mean Field Bias (MFB) adjustment.

use crate::error::{Error, Result};

/// Configuration for merging NWP background rainfall with higher-resolution radar or satellite QPE.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RainfallFusionConfig {
    /// Weight assigned to radar/satellite QPE where available, in `[0.0, 1.0]`.
    pub qpe_weight: f64,
    /// When `true`, preserves intense convective peaks (`max(blended, qpe)`) above `convective_threshold_mm_hr`
    /// so localized cloudbursts are not diluted by coarse NWP smoothing.
    pub preserve_convective_peaks: bool,
    /// Rainfall intensity threshold (`mm/hr`) above which peak preservation activates.
    pub convective_threshold_mm_hr: f64,
    /// Minimum and maximum bounds on the gauge Mean Field Bias (MFB) multiplier.
    pub bias_clamp: (f64, f64),
    /// Minimum total gauge rainfall (`mm/hr`) required before applying MFB scaling.
    pub min_gauge_sum_mm_hr: f64,
}

impl Default for RainfallFusionConfig {
    fn default() -> Self {
        Self {
            qpe_weight: 0.75,
            preserve_convective_peaks: true,
            convective_threshold_mm_hr: 15.0,
            bias_clamp: (0.5, 2.5),
            min_gauge_sum_mm_hr: 2.0,
        }
    }
}

/// Computes the clamped Mean Field Bias (MFB) ratio `sum(gauges) / sum(qpe_at_gauges)`.
///
/// Returns `1.0` when gauge or QPE totals are below `min_gauge_sum_mm_hr` or nonfinite.
pub fn mean_field_bias_factor(
    gauge_mm_hr: &[f64],
    qpe_at_gauges_mm_hr: &[f64],
    bias_clamp: (f64, f64),
    min_gauge_sum_mm_hr: f64,
) -> f64 {
    if gauge_mm_hr.len() != qpe_at_gauges_mm_hr.len() || gauge_mm_hr.is_empty() {
        return 1.0;
    }
    let mut sum_g = 0.0;
    let mut sum_q = 0.0;
    for (&g, &q) in gauge_mm_hr.iter().zip(qpe_at_gauges_mm_hr) {
        if g.is_finite() && q.is_finite() && g >= 0.0 && q >= 0.0 {
            sum_g += g;
            sum_q += q;
        }
    }
    if sum_g < min_gauge_sum_mm_hr || sum_q <= 1e-6 {
        return 1.0;
    }
    let (lo, hi) = (bias_clamp.0.max(0.1), bias_clamp.1.max(bias_clamp.0));
    (sum_g / sum_q).clamp(lo, hi)
}

/// Merges a coarse NWP background rainfall grid (`mm/hr`) with an optional radar/satellite QPE grid
/// (`None` where radar/satellite coverage is missing) and optional gauge MFB adjustment.
pub fn fuse_rainfall_grids(
    nwp_mm_hr: &[f64],
    qpe_mm_hr: &[Option<f64>],
    gauge_bias_factor: f64,
    config: &RainfallFusionConfig,
) -> Result<Vec<f64>> {
    if nwp_mm_hr.len() != qpe_mm_hr.len() {
        return Err(Error::Config(format!(
            "rainfall fusion length mismatch: nwp={} != qpe={}",
            nwp_mm_hr.len(),
            qpe_mm_hr.len()
        )));
    }
    if !config.qpe_weight.is_finite() || !(0.0..=1.0).contains(&config.qpe_weight) {
        return Err(Error::Config(format!(
            "qpe_weight={} must be in [0.0, 1.0]",
            config.qpe_weight
        )));
    }
    let bias = if gauge_bias_factor.is_finite() && gauge_bias_factor > 0.0 {
        gauge_bias_factor
    } else {
        1.0
    };
    let w = config.qpe_weight;
    let mut out = Vec::with_capacity(nwp_mm_hr.len());
    for (&nwp_raw, &qpe_opt) in nwp_mm_hr.iter().zip(qpe_mm_hr) {
        let nwp = if nwp_raw.is_finite() && nwp_raw > 0.0 {
            nwp_raw
        } else {
            0.0
        };
        let merged = match qpe_opt {
            Some(q_raw) if q_raw.is_finite() && q_raw >= 0.0 => {
                let q = q_raw * bias;
                let blend = w * q + (1.0 - w) * nwp;
                if config.preserve_convective_peaks && q >= config.convective_threshold_mm_hr {
                    blend.max(q)
                } else {
                    blend
                }
            }
            _ => nwp,
        };
        out.push(merged);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn convective_cloudburst_is_preserved_above_threshold() -> Result<()> {
        let cfg = RainfallFusionConfig::default();
        // NWP smooths localized 65 mm/hr convective storm down to 9.8 mm/hr.
        let nwp = [9.8, 4.0, 1.0];
        let qpe = [Some(65.0), Some(6.0), None];
        let fused = fuse_rainfall_grids(&nwp, &qpe, 1.0, &cfg)?;
        // Peak convective cell preserved verbatim at 65.0 mm/hr.
        assert!((fused[0] - 65.0).abs() < 1e-12);
        // Moderate rain uses 0.75 * 6.0 + 0.25 * 4.0 = 5.5 mm/hr.
        assert!((fused[1] - 5.5).abs() < 1e-12);
        // Missing radar cell falls back cleanly to NWP 1.0 mm/hr.
        assert!((fused[2] - 1.0).abs() < 1e-12);
        Ok(())
    }

    #[test]
    fn mean_field_bias_scales_and_clamps_radar_against_gauges() {
        let cfg = RainfallFusionConfig::default();
        let mfb = mean_field_bias_factor(&[30.0, 20.0], &[15.0, 10.0], cfg.bias_clamp, 2.0);
        assert!((mfb - 2.0).abs() < 1e-12);
        // Extreme ratio is clamped at upper bound 2.5.
        let clamped = mean_field_bias_factor(&[100.0], &[10.0], cfg.bias_clamp, 2.0);
        assert!((clamped - 2.5).abs() < 1e-12);
        // Dry gauges return neutral factor 1.0.
        let dry = mean_field_bias_factor(&[0.2, 0.3], &[0.1, 0.1], cfg.bias_clamp, 2.0);
        assert!((dry - 1.0).abs() < 1e-12);
    }
}
