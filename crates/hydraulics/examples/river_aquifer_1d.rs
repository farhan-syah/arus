//! Generic CLI runner for DEM mainstem extraction and coupled 1D-2D river-aquifer runs.

use arus_geo::TerrainGrid;
use arus_hydraulics::{
    BatchNetworkJob, CoastalRoutingSpec, ForecastRunSpec, HydraulicGeometryConfig,
    HydrologyRefInput, RiverNetworkSpec, RiverReachAquiferSpec, compute_hand_grid,
    extract_mainstem_reach, extract_river_network, run_coastal_routing, run_forecast_spec,
    run_hydrology_ref, run_network_batch_parallel, run_river_aquifer_reach, run_river_network,
};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some("--run-coastal-routing") {
        let spec_path = args
            .get(1)
            .ok_or("usage: river_aquifer_1d --run-coastal-routing <spec.json>")?;
        let spec: CoastalRoutingSpec = serde_json::from_str(&std::fs::read_to_string(spec_path)?)?;
        let report = run_coastal_routing(&spec)?;
        println!("{}", serde_json::to_string(&report)?);
        return Ok(());
    }
    if args.first().map(String::as_str) == Some("--run-forecast-spec") {
        let spec_path = args
            .get(1)
            .ok_or("usage: river_aquifer_1d --run-forecast-spec <spec.json>")?;
        let spec: ForecastRunSpec = serde_json::from_str(&std::fs::read_to_string(spec_path)?)?;
        let report = run_forecast_spec(&spec)?;
        println!("{}", serde_json::to_string(&report)?);
        return Ok(());
    }
    if args.first().map(String::as_str) == Some("--run-hydrology-ref") {
        let input_path = args
            .get(1)
            .ok_or("usage: river_aquifer_1d --run-hydrology-ref <input.json>")?;
        let input: HydrologyRefInput =
            serde_json::from_str(&std::fs::read_to_string(input_path)?)?;
        let report = run_hydrology_ref(&input)?;
        println!("{}", serde_json::to_string(&report)?);
        return Ok(());
    }
    if args.first().map(String::as_str) == Some("--run-batch") {
        let manifest_path = args
            .get(1)
            .ok_or("usage: river_aquifer_1d --run-batch <jobs.json> [max_workers]")?;
        let max_workers = args
            .get(2)
            .and_then(|s| s.parse::<usize>().ok())
            .unwrap_or_else(|| {
                std::thread::available_parallelism()
                    .map(|n| n.get())
                    .unwrap_or(4)
            });
        let jobs: Vec<BatchNetworkJob> =
            serde_json::from_str(&std::fs::read_to_string(manifest_path)?)?;
        let results = run_network_batch_parallel(&jobs, max_workers);
        println!("{}", serde_json::to_string(&results)?);
        return Ok(());
    }
    if args.first().map(String::as_str) == Some("--compute-hand") {
        let terrain_path = args
            .get(1)
            .ok_or("usage: river_aquifer_1d --compute-hand <terrain.json> <streams.json>")?;
        let streams_path = args
            .get(2)
            .ok_or("usage: river_aquifer_1d --compute-hand <terrain.json> <streams.json>")?;
        let terrain: TerrainGrid = serde_json::from_str(&std::fs::read_to_string(terrain_path)?)?;
        let streams: Vec<usize> = serde_json::from_str(&std::fs::read_to_string(streams_path)?)?;
        let hand = compute_hand_grid(&terrain, &streams)?;
        println!("{}", serde_json::to_string(&hand)?);
        return Ok(());
    }
    if args.first().map(String::as_str) == Some("--run-network") {
        let spec_path = args
            .get(1)
            .ok_or("usage: river_aquifer_1d --run-network <network_spec.json>")?;
        let spec: RiverNetworkSpec = serde_json::from_str(&std::fs::read_to_string(spec_path)?)?;
        let report = run_river_network(&spec)?;
        println!("{}", serde_json::to_string(&report)?);
        return Ok(());
    }
    if args.first().map(String::as_str) == Some("--extract-network") {
        let terrain_path = args
            .get(1)
            .ok_or("usage: river_aquifer_1d --extract-network <terrain.json> [config.json]")?;
        let terrain: TerrainGrid = serde_json::from_str(&std::fs::read_to_string(terrain_path)?)?;
        let cfg = match args.get(2) {
            Some(cfg_path) => serde_json::from_str(&std::fs::read_to_string(cfg_path)?)?,
            None => HydraulicGeometryConfig::default(),
        };
        let extracted = extract_river_network(&terrain, &cfg)?;
        println!("{}", serde_json::to_string(&extracted)?);
        return Ok(());
    }
    if args.first().map(String::as_str) == Some("--extract") {
        let terrain_path = args
            .get(1)
            .ok_or("usage: river_aquifer_1d --extract <terrain.json> [config.json]")?;
        let terrain: TerrainGrid = serde_json::from_str(&std::fs::read_to_string(terrain_path)?)?;
        let cfg = match args.get(2) {
            Some(cfg_path) => {
                serde_json::from_str(&std::fs::read_to_string(cfg_path)?)?
            }
            None => HydraulicGeometryConfig::default(),
        };
        let extracted = extract_mainstem_reach(&terrain, &cfg)?;
        println!("{}", serde_json::to_string(&extracted)?);
        return Ok(());
    }
    let path = args
        .first()
        .ok_or("usage: river_aquifer_1d <spec.json> | --extract <terrain.json> [config.json]")?;
    let raw = std::fs::read_to_string(path)?;
    let spec: RiverReachAquiferSpec = serde_json::from_str(&raw)?;
    let report = run_river_aquifer_reach(&spec)?;
    println!("{}", serde_json::to_string_pretty(&report)?);
    Ok(())
}
