//! Public source catalogs and bounded raw acquisition.

mod catalog;
mod collector;
mod error;
mod http;
pub mod meteo;
mod models;
mod parameters;
mod planning;
pub mod rain_fusion;
mod rate;
mod response;
mod state;

pub use catalog::validate;
pub use collector::{SyncItem, SyncOptions, SyncReport, sync};
pub use error::{Error, Result};
pub use meteo::{
    FloodDailyForecast, HourlyModelSeries, MarineHourlyForecast, MultiModelHourlyForecast,
    parse_open_meteo_flood, parse_open_meteo_hourly, parse_open_meteo_marine,
};
pub use models::{
    AccessClass, Catalog, Collection, Collections, ConnectorKind, DataClass, License, Source,
};
pub use planning::{CollectionStatus, PlanItem, plan, status};
pub use rain_fusion::{RainfallFusionConfig, fuse_rainfall_grids, mean_field_bias_factor};
pub use response::ValidationSummary;
