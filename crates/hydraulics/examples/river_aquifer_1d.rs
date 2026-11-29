//! Generic CLI runner executing a [`RiverReachAquiferSpec`] JSON file and printing JSON output.

use arus_hydraulics::{RiverReachAquiferSpec, run_river_aquifer_reach};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let path = std::env::args()
        .nth(1)
        .ok_or("usage: river_aquifer_1d <spec.json>")?;
    let raw = std::fs::read_to_string(&path)?;
    let spec: RiverReachAquiferSpec = serde_json::from_str(&raw)?;
    let report = run_river_aquifer_reach(&spec)?;
    println!("{}", serde_json::to_string_pretty(&report)?);
    Ok(())
}
