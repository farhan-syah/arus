//! Generic CLI runner executing `arus_ingest::rain_fusion` on JSON input grids.

use arus_ingest::{RainfallFusionConfig, fuse_rainfall_grids, mean_field_bias_factor};
use serde::{Deserialize, Serialize};

#[derive(Deserialize)]
struct FusionRequest {
    nwp_mm_hr: Vec<f64>,
    qpe_mm_hr: Vec<Option<f64>>,
    #[serde(default)]
    gauge_mm_hr: Vec<f64>,
    #[serde(default)]
    qpe_at_gauges_mm_hr: Vec<f64>,
}

#[derive(Serialize)]
struct FusionResponse {
    bias_factor: f64,
    fused_mm_hr: Vec<f64>,
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let path = std::env::args()
        .nth(1)
        .ok_or("usage: fuse_rain_cli <request.json>")?;
    let req: FusionRequest = serde_json::from_str(&std::fs::read_to_string(path)?)?;
    let cfg = RainfallFusionConfig::default();
    let bias = mean_field_bias_factor(
        &req.gauge_mm_hr,
        &req.qpe_at_gauges_mm_hr,
        cfg.bias_clamp,
        cfg.min_gauge_sum_mm_hr,
    );
    let fused = fuse_rainfall_grids(&req.nwp_mm_hr, &req.qpe_mm_hr, bias, &cfg)?;
    println!(
        "{}",
        serde_json::to_string(&FusionResponse {
            bias_factor: bias,
            fused_mm_hr: fused,
        })?
    );
    Ok(())
}
