//! Public Axum HTTP API serving immutable archived ARUS runs, interactive simulations, and the 3D web portal.

pub mod basin_jobs;
pub mod config;
pub mod context;
pub mod mcp;
pub mod sim;
pub mod video;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use arus_api_types::{
    API_SCHEMA_VERSION, ApiLocationOutlook, ApiSourceSummary, ExecutionPlanDecision,
    ExecutionPlanRequest,
};
use arus_assets::Archive;
use arus_geo::TerrainGrid;
use arus_hydraulics::{
    AtlasTerrainManifest, BasinFlowGraph, BasinFlowIndex, CatchmentRainCsrFile, ExecutionPlanner, ExtractedRiverNetwork,
    HydraulicGeometryConfig, RiverNetworkReport, RiverNetworkSpec, extract_river_network,
    run_river_network_cancellable,
};
use arus_ingest::{AccessClass, Catalog, DataClass};
use arus_storage::{PublishedPointer, RunIndex, RunRecord, RunStore};
use arus_web::{
    FONT_INTER_400, FONT_INTER_500, FONT_INTER_600, FONT_JBMONO_400, FONT_JBMONO_500, Locale,
    MAPLIBRE_CSS, MAPLIBRE_JS, SIM_WORKER_JS, STUDIO_CSS, STUDIO_JS, StudioSeoMetadata,
    render_index_page_html, render_run_page_html, render_sources_page_html,
    render_studio_page_html_with_seo, studio_module_asset,
};
use axum::body::Body;
use axum::extract::{DefaultBodyLimit, Path, Query, State};
use axum::http::{StatusCode, header};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use tokio::sync::Semaphore;

use crate::basin_jobs::{BasinJobRecord, BasinJobRequest, BasinJobStore};
use crate::config::{RuntimeMode, ServerConfig};
use crate::context::load_context_async;
use crate::sim::{
    CompareSimulationsResponse, CreateSimulationRequest, InteractiveStore, JobStore,
    MAX_BODY_BYTES, MAX_CONCURRENT_SIMS, RunGridResponse, SIM_TIMEOUT_SECS, SimulationJobRecord,
    SimulationSummaryResponse, export_envelope_csv, export_max_depth_ascii,
};

const MAX_RIVER_NETWORK_EXTRACT_BODY_BYTES: usize = 16 * 1024 * 1024;
const MAX_RIVER_NETWORK_RUN_BODY_BYTES: usize = 32 * 1024 * 1024;
const MAX_JOB_BODY_BYTES: usize = 32 * 1024 * 1024;
const MAX_RIVER_NETWORK_STEPS: usize = 168;
const MAX_HOSTED_BASIN_JOB_STEPS: usize = 48;
const MAX_RIVER_NETWORK_WORKLOAD: usize = 200_000;
const RIVER_NETWORK_PERMIT_WAIT_SECS: u64 = 3;
const WEATHER_CACHE_MAX_BYTES: usize = 64 * 1024 * 1024;
const WEATHER_CACHE_TTL_SECS: u64 = 30 * 60;
const BASIN_GRID_CACHE_MAX_BYTES: usize = 32 * 1024 * 1024;
pub(crate) const PNG_DECODE_LIMIT_BYTES: usize = 16 * 1024 * 1024;
const TELEMETRY_MAX_REQUESTS_PER_WINDOW: usize = 30;
const TELEMETRY_WINDOW_SECS: u64 = 60;
const TELEMETRY_MAX_LOG_BYTES: u64 = 5 * 1024 * 1024;

#[derive(Debug)]
pub(crate) struct DecodedWeatherFrame {
    pub(crate) rgba: Vec<u8>,
    pub(crate) width: usize,
    pub(crate) height: usize,
    pub(crate) channels: usize,
}

#[derive(Debug)]
struct WeatherCacheEntry {
    frame: Arc<DecodedWeatherFrame>,
    inserted_at: Instant,
    last_used_seq: u64,
    bytes: usize,
}

#[derive(Debug)]
struct WeatherCacheInner {
    entries: HashMap<String, WeatherCacheEntry>,
    total_bytes: usize,
    seq: u64,
}

/// Byte-bounded LRU + TTL cache for decoded weather and radar PNG frames.
#[derive(Debug)]
pub(crate) struct WeatherPointCache {
    inner: Mutex<WeatherCacheInner>,
    max_bytes: usize,
    ttl: Duration,
}

impl WeatherPointCache {
    fn new(max_bytes: usize, ttl: Duration) -> Self {
        Self {
            inner: Mutex::new(WeatherCacheInner {
                entries: HashMap::new(),
                total_bytes: 0,
                seq: 0,
            }),
            max_bytes,
            ttl,
        }
    }

    pub(crate) fn get(&self, key: &str) -> Option<Arc<DecodedWeatherFrame>> {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let now = Instant::now();
        let expired = inner
            .entries
            .get(key)
            .is_some_and(|e| now.duration_since(e.inserted_at) > self.ttl);
        if expired {
            if let Some(removed) = inner.entries.remove(key) {
                inner.total_bytes = inner.total_bytes.saturating_sub(removed.bytes);
            }
            return None;
        }
        inner.seq = inner.seq.wrapping_add(1);
        let seq = inner.seq;
        let entry = inner.entries.get_mut(key)?;
        entry.last_used_seq = seq;
        Some(Arc::clone(&entry.frame))
    }

    pub(crate) fn insert(&self, key: String, frame: Arc<DecodedWeatherFrame>) {
        let bytes = frame.rgba.len();
        if bytes > self.max_bytes {
            return;
        }
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let now = Instant::now();

        // Purge expired entries first.
        let expired_keys: Vec<String> = inner
            .entries
            .iter()
            .filter(|(_, e)| now.duration_since(e.inserted_at) > self.ttl)
            .map(|(k, _)| k.clone())
            .collect();
        for ek in expired_keys {
            if let Some(removed) = inner.entries.remove(&ek) {
                inner.total_bytes = inner.total_bytes.saturating_sub(removed.bytes);
            }
        }

        if let Some(prev) = inner.entries.remove(&key) {
            inner.total_bytes = inner.total_bytes.saturating_sub(prev.bytes);
        }

        while inner.total_bytes.saturating_add(bytes) > self.max_bytes {
            let lru_key = inner
                .entries
                .iter()
                .min_by_key(|(_, e)| e.last_used_seq)
                .map(|(k, _)| k.clone());
            let Some(evict_key) = lru_key else {
                break;
            };
            if let Some(removed) = inner.entries.remove(&evict_key) {
                inner.total_bytes = inner.total_bytes.saturating_sub(removed.bytes);
            }
        }

        inner.seq = inner.seq.wrapping_add(1);
        let seq = inner.seq;
        inner.total_bytes = inner.total_bytes.saturating_add(bytes);
        inner.entries.insert(
            key,
            WeatherCacheEntry {
                frame,
                inserted_at: now,
                last_used_seq: seq,
                bytes,
            },
        );
    }

    #[cfg(test)]
    fn total_bytes(&self) -> usize {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .total_bytes
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entries
            .len()
    }
}

/// Cached live hydrodynamic basin grid parsed from `live/<basin>/grid.json`.
#[derive(Debug)]
pub(crate) struct CachedBasinGrid {
    pub(crate) id: String,
    pub(crate) bounds: [f64; 4],
    pub(crate) cols: usize,
    pub(crate) rows: usize,
    pub(crate) max_depth_m: Vec<f32>,
    pub(crate) mtime_utc: Option<String>,
}

#[derive(Debug)]
struct BasinGridCacheEntry {
    grid: Arc<CachedBasinGrid>,
    last_used_seq: u64,
    bytes: usize,
}

#[derive(Debug)]
struct BasinGridCacheInner {
    entries: HashMap<String, BasinGridCacheEntry>,
    total_bytes: usize,
    seq: u64,
}

/// Byte-bounded mtime-keyed cache for parsed live basin depth grids.
#[derive(Debug)]
pub(crate) struct BasinGridCache {
    inner: Mutex<BasinGridCacheInner>,
    max_bytes: usize,
}

impl BasinGridCache {
    fn new(max_bytes: usize) -> Self {
        Self {
            inner: Mutex::new(BasinGridCacheInner {
                entries: HashMap::new(),
                total_bytes: 0,
                seq: 0,
            }),
            max_bytes,
        }
    }

    pub(crate) fn get(&self, key: &str) -> Option<Arc<CachedBasinGrid>> {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        inner.seq = inner.seq.wrapping_add(1);
        let seq = inner.seq;
        let entry = inner.entries.get_mut(key)?;
        entry.last_used_seq = seq;
        Some(Arc::clone(&entry.grid))
    }

    pub(crate) fn insert(&self, key: String, grid: Arc<CachedBasinGrid>) {
        let bytes = grid.max_depth_m.len().saturating_mul(4);
        if bytes > self.max_bytes {
            return;
        }
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(prev) = inner.entries.remove(&key) {
            inner.total_bytes = inner.total_bytes.saturating_sub(prev.bytes);
        }
        while inner.total_bytes.saturating_add(bytes) > self.max_bytes {
            let lru_key = inner
                .entries
                .iter()
                .min_by_key(|(_, e)| e.last_used_seq)
                .map(|(k, _)| k.clone());
            let Some(evict_key) = lru_key else {
                break;
            };
            if let Some(removed) = inner.entries.remove(&evict_key) {
                inner.total_bytes = inner.total_bytes.saturating_sub(removed.bytes);
            }
        }
        inner.seq = inner.seq.wrapping_add(1);
        let seq = inner.seq;
        inner.total_bytes = inner.total_bytes.saturating_add(bytes);
        inner.entries.insert(
            key,
            BasinGridCacheEntry {
                grid,
                last_used_seq: seq,
                bytes,
            },
        );
    }
}

/// Resolves the active immutable release root (`river-atlas/current`) when `manifest.json`
/// exists inside it, checking both `dir` and sibling `../data`. Returns `None` when absent.
pub(crate) fn resolve_active_release_root(dir: &std::path::Path) -> Option<PathBuf> {
    let cur = dir.join("river-atlas/current");
    if cur.join("manifest.json").is_file() {
        return Some(cur);
    }
    if let Some(parent) = dir.parent() {
        let sib = parent.join("data/river-atlas/current");
        if sib.join("manifest.json").is_file() {
            return Some(sib);
        }
    }
    None
}

fn sha256_hex_file(path: &std::path::Path) -> std::io::Result<(String, u64)> {
    use sha2::{Digest, Sha256};
    use std::io::Read;
    let mut f = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        total += n as u64;
    }
    let hex: String = hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    Ok((hex, total))
}

/// Mandatory artifact keys required in every valid immutable release manifest.
pub(crate) const MANDATORY_RELEASE_ARTIFACTS: &[&str] = &[
    "bfg_v3",
    "csr",
    "reach_solver_crosswalk",
    "atlas_query_index",
    "hydro_pmtiles",
    "catchments_pmtiles",
];

/// Validates mandatory inventory presence, artifact SHA256 digests, and sizes declared
/// inside an immutable release manifest. Rejects incomplete (e.g. 1-artifact) manifests.
pub(crate) fn validate_release_integrity(
    release_root: &std::path::Path,
    manifest: &AtlasTerrainManifest,
) -> Result<(), String> {
    for &req in MANDATORY_RELEASE_ARTIFACTS {
        if !manifest.artifacts.contains_key(req) {
            return Err(format!("missing mandatory release artifact key '{req}'"));
        }
    }
    for (name, entry) in &manifest.artifacts {
        let Some(rel) = entry.path.as_deref() else {
            continue;
        };
        let p = release_root.join(rel);
        if !p.is_file() {
            return Err(format!("missing release artifact '{name}' at '{rel}'"));
        }
        let (hex, bytes) =
            sha256_hex_file(&p).map_err(|e| format!("failed to read '{name}': {e}"))?;
        if bytes != entry.bytes || !hex.eq_ignore_ascii_case(&entry.sha256) {
            return Err(format!(
                "digest mismatch for release artifact '{name}': expected {} ({} B), got {hex} ({bytes} B)",
                entry.sha256, entry.bytes
            ));
        }
    }
    Ok(())
}

/// Resolves an artifact path from the active immutable release snapshot when present.
///
/// Never falls back to flat files when `river-atlas/current/manifest.json` exists, unless
/// `ARUS_LEGACY_FLAT_MODE=1` is explicitly configured.
fn resolve_release_or_flat(
    dir: &std::path::Path,
    release_rel: &str,
    flat_rel: &str,
) -> Option<PathBuf> {
    if let Some(root) = resolve_active_release_root(dir) {
        let cand = root.join(release_rel);
        if cand.is_file() {
            return Some(cand);
        }
        let allow_legacy = std::env::var("ARUS_LEGACY_FLAT_MODE")
            .ok()
            .is_some_and(|v| v.trim() == "1");
        if !allow_legacy {
            return None;
        }
    }
    resolve_data_file(dir, flat_rel)
}

/// Mtime-checked in-memory cache for `basin-flow-graph`.
#[derive(Debug, Default)]
pub(crate) struct BasinFlowCache {
    inner: Mutex<Option<(PathBuf, u64, u32, Arc<LoadedFile<BasinFlowIndex>>)>>,
}

impl BasinFlowCache {
    pub(crate) fn load(&self, dir: &std::path::Path) -> Option<Arc<LoadedFile<BasinFlowIndex>>> {
        let path = resolve_release_or_flat(
            dir,
            "graph/basin-flow-graph.v3.json",
            "basin-flow-graph.v3.json",
        )
        .or_else(|| resolve_data_file(dir, "basin-flow-graph.v2.json"))
        .or_else(|| resolve_data_file(dir, "basin-flow-graph.v1.json"))?;
        let (mtime_utc, mtime_epoch_s, (ms, mns)) = file_mtime_info(&path);
        {
            let guard = self
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some((ref p, s, ns, ref cached)) = *guard
                && p == &path
                && s == ms
                && ns == mns
            {
                return Some(Arc::clone(cached));
            }
        }
        let raw = std::fs::read(&path).ok()?;
        let graph: BasinFlowGraph = serde_json::from_slice(&raw).ok()?;
        let index = BasinFlowIndex::from_graph(graph);
        index.validate_topology().ok()?;
        let loaded = Arc::new(LoadedFile {
            data: index,
            mtime_utc,
            mtime_epoch_s,
        });
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *guard = Some((path, ms, mns, Arc::clone(&loaded)));
        Some(loaded)
    }
}

/// Cached immutable release / manifest status.
#[derive(Debug, Clone)]
pub(crate) struct LoadedTerrainManifest {
    pub(crate) manifest: AtlasTerrainManifest,
    pub(crate) integrity_ok: bool,
    pub(crate) degraded_reason: Option<String>,
}

/// Mtime-checked in-memory cache for `river-atlas/current/manifest.json` or `atlas-terrain-manifest.json`.
#[derive(Debug, Default)]
pub(crate) struct AtlasTerrainManifestCache {
    inner: Mutex<Option<(PathBuf, u64, u32, Arc<LoadedFile<LoadedTerrainManifest>>)>>,
}

impl AtlasTerrainManifestCache {
    pub(crate) fn load(
        &self,
        dir: &std::path::Path,
    ) -> Option<Arc<LoadedFile<LoadedTerrainManifest>>> {
        let (path, release_root) = if let Some(root) = resolve_active_release_root(dir) {
            (root.join("manifest.json"), Some(root))
        } else {
            (resolve_data_file(dir, "atlas-terrain-manifest.json")?, None)
        };
        let (mtime_utc, mtime_epoch_s, (ms, mns)) = file_mtime_info(&path);
        {
            let guard = self
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some((ref p, s, ns, ref cached)) = *guard
                && p == &path
                && s == ms
                && ns == mns
            {
                return Some(Arc::clone(cached));
            }
        }
        let raw = std::fs::read(&path).ok()?;
        let manifest: AtlasTerrainManifest = serde_json::from_slice(&raw).ok()?;
        let (integrity_ok, degraded_reason) = if let Some(root) = release_root.as_deref() {
            match validate_release_integrity(root, &manifest) {
                Ok(()) => (true, None),
                Err(e) => (false, Some(e)),
            }
        } else {
            (true, None)
        };
        let loaded = Arc::new(LoadedFile {
            data: LoadedTerrainManifest {
                manifest,
                integrity_ok,
                degraded_reason,
            },
            mtime_utc,
            mtime_epoch_s,
        });
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *guard = Some((path, ms, mns, Arc::clone(&loaded)));
        Some(loaded)
    }
}

/// Mtime-checked in-memory cache for `catchment-rain-weights.csr.json`.
#[derive(Debug, Default)]
pub(crate) struct CatchmentRainCsrCache {
    inner: Mutex<Option<(PathBuf, u64, u32, Arc<LoadedFile<CatchmentRainCsrFile>>)>>,
}

impl CatchmentRainCsrCache {
    pub(crate) fn load(
        &self,
        dir: &std::path::Path,
    ) -> Option<Arc<LoadedFile<CatchmentRainCsrFile>>> {
        let path = resolve_release_or_flat(
            dir,
            "operators/catchment-rain-weights.csr.json",
            "catchment-rain-weights.csr.json",
        )?;
        let (mtime_utc, mtime_epoch_s, (ms, mns)) = file_mtime_info(&path);
        {
            let guard = self
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some((ref p, s, ns, ref cached)) = *guard
                && p == &path
                && s == ms
                && ns == mns
            {
                return Some(Arc::clone(cached));
            }
        }
        let raw = std::fs::read(&path).ok()?;
        let csr = CatchmentRainCsrFile::from_json_slice(&raw).ok()?;
        let loaded = Arc::new(LoadedFile {
            data: csr,
            mtime_utc,
            mtime_epoch_s,
        });
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *guard = Some((path, ms, mns, Arc::clone(&loaded)));
        Some(loaded)
    }
}

/// File payload paired with filesystem mtime metadata for provenance envelopes.
#[derive(Debug, Clone)]
pub(crate) struct LoadedFile<T> {
    pub(crate) data: T,
    pub(crate) mtime_utc: Option<String>,
    pub(crate) mtime_epoch_s: Option<i64>,
}

pub(crate) fn format_utc_rfc3339(ts_secs: i64) -> Option<String> {
    let dt = time::OffsetDateTime::from_unix_timestamp(ts_secs).ok()?;
    dt.format(&time::format_description::well_known::Rfc3339)
        .ok()
}

pub(crate) fn parse_utc_rfc3339_secs(raw: &str) -> Option<i64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    time::OffsetDateTime::parse(trimmed, &time::format_description::well_known::Rfc3339)
        .ok()
        .map(|dt| dt.unix_timestamp())
}

pub(crate) fn file_mtime_info(path: &std::path::Path) -> (Option<String>, Option<i64>, (u64, u32)) {
    let Ok(meta) = std::fs::metadata(path) else {
        return (None, None, (0, 0));
    };
    let Ok(modified) = meta.modified() else {
        return (None, None, (0, 0));
    };
    let Ok(dur) = modified.duration_since(std::time::UNIX_EPOCH) else {
        return (None, None, (0, 0));
    };
    let secs_u64 = dur.as_secs();
    let nanos = dur.subsec_nanos();
    let secs_i64 = i64::try_from(secs_u64).ok();
    let rfc = secs_i64.and_then(format_utc_rfc3339);
    (rfc, secs_i64, (secs_u64, nanos))
}

pub(crate) fn load_json_file<T: serde::de::DeserializeOwned>(
    dir: &std::path::Path,
    fname: &str,
) -> Option<LoadedFile<T>> {
    let path = resolve_data_file(dir, fname)?;
    let (mtime_utc, mtime_epoch_s, _) = file_mtime_info(&path);
    let raw = std::fs::read(&path).ok()?;
    let data = serde_json::from_slice::<T>(&raw).ok()?;
    Some(LoadedFile {
        data,
        mtime_utc,
        mtime_epoch_s,
    })
}

pub(crate) fn decode_png_cached(
    cache: &WeatherPointCache,
    path: &std::path::Path,
) -> Option<Arc<DecodedWeatherFrame>> {
    let (_, _, (mtime_s, mtime_ns)) = file_mtime_info(path);
    let key = format!("{}#{mtime_s}:{mtime_ns}", path.display());
    if let Some(hit) = cache.get(&key) {
        return Some(hit);
    }
    let file = std::fs::File::open(path).ok()?;
    let mut decoder = png::Decoder::new(std::io::BufReader::new(file));
    decoder.set_limits(png::Limits {
        bytes: PNG_DECODE_LIMIT_BYTES,
    });
    let mut reader = decoder.read_info().ok()?;
    let out_size = reader.output_buffer_size();
    if out_size > PNG_DECODE_LIMIT_BYTES {
        return None;
    }
    let mut buf = vec![0u8; out_size];
    let info = reader.next_frame(&mut buf).ok()?;
    buf.truncate(info.buffer_size());
    let channels = match info.color_type {
        png::ColorType::Rgba => 4usize,
        png::ColorType::Rgb => 3usize,
        png::ColorType::GrayscaleAlpha => 2usize,
        png::ColorType::Grayscale => 1usize,
        _ => return None,
    };
    let width = info.width as usize;
    let height = info.height as usize;
    if width == 0 || height == 0 || buf.len() < width.saturating_mul(height).saturating_mul(channels) {
        return None;
    }
    let decoded = Arc::new(DecodedWeatherFrame {
        rgba: buf,
        width,
        height,
        channels,
    });
    cache.insert(key, Arc::clone(&decoded));
    Some(decoded)
}

#[derive(Debug)]
struct TelemetryWindow {
    window_start: Instant,
    count: usize,
}

/// In-memory fixed-window rate limiter protecting public client-error telemetry writes.
#[derive(Debug)]
struct TelemetryRateLimiter {
    inner: Mutex<TelemetryWindow>,
    max_requests: usize,
    window: Duration,
}

impl TelemetryRateLimiter {
    fn new(max_requests: usize, window: Duration) -> Self {
        Self {
            inner: Mutex::new(TelemetryWindow {
                window_start: Instant::now(),
                count: 0,
            }),
            max_requests,
            window,
        }
    }

    fn try_acquire(&self) -> bool {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let now = Instant::now();
        if now.duration_since(inner.window_start) >= self.window {
            inner.window_start = now;
            inner.count = 0;
        }
        if inner.count >= self.max_requests {
            return false;
        }
        inner.count += 1;
        true
    }
}

fn append_telemetry_line(log_path: &std::path::Path, line: &str, max_bytes: u64) {
    use std::io::Write;
    if let Some(parent) = log_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let current_len = std::fs::metadata(log_path).map(|m| m.len()).unwrap_or(0);
    if current_len.saturating_add(line.len() as u64) > max_bytes {
        let mut rotated_os = log_path.as_os_str().to_os_string();
        rotated_os.push(".1");
        let rotated_path = PathBuf::from(rotated_os);
        let _ = std::fs::rename(log_path, &rotated_path);
    }
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log_path)
    {
        let _ = file.write_all(line.as_bytes());
    }
}

/// Shared state backing the ARUS API router.
#[derive(Debug, Clone)]
pub struct ApiState {
    archive: Arc<Archive>,
    catalog_path: Option<PathBuf>,
    pub(crate) context_dir: Option<PathBuf>,
    interactive: Arc<InteractiveStore>,
    jobs: Arc<JobStore>,
    basin_jobs: Arc<BasinJobStore>,
    pub(crate) config: Arc<ServerConfig>,
    river_network_semaphore: Arc<Semaphore>,
    pub(crate) weather_cache: Arc<WeatherPointCache>,
    pub(crate) basin_grid_cache: Arc<BasinGridCache>,
    pub(crate) basin_flow_cache: Arc<BasinFlowCache>,
    pub(crate) catchment_rain_csr_cache: Arc<CatchmentRainCsrCache>,
    pub(crate) terrain_manifest_cache: Arc<AtlasTerrainManifestCache>,
    pub(crate) mcp_limiter: Arc<mcp::McpRateLimiter>,
    telemetry_limiter: Arc<TelemetryRateLimiter>,
    telemetry_write_lock: Arc<Mutex<()>>,
}

impl ApiState {
    /// Opens an archive root for read-only API serving plus bounded in-memory interactive runs.
    pub fn open(archive_root: &std::path::Path) -> Result<Self, arus_assets::Error> {
        Ok(Self {
            archive: Arc::new(Archive::open(archive_root)?),
            catalog_path: None,
            context_dir: None,
            interactive: Arc::new(InteractiveStore::default()),
            jobs: Arc::new(JobStore::default()),
            basin_jobs: Arc::new(BasinJobStore::default()),
            config: Arc::new(ServerConfig::default()),
            river_network_semaphore: Arc::new(Semaphore::new(MAX_CONCURRENT_SIMS)),
            weather_cache: Arc::new(WeatherPointCache::new(
                WEATHER_CACHE_MAX_BYTES,
                Duration::from_secs(WEATHER_CACHE_TTL_SECS),
            )),
            basin_grid_cache: Arc::new(BasinGridCache::new(BASIN_GRID_CACHE_MAX_BYTES)),
            basin_flow_cache: Arc::new(BasinFlowCache::default()),
            catchment_rain_csr_cache: Arc::new(CatchmentRainCsrCache::default()),
            terrain_manifest_cache: Arc::new(AtlasTerrainManifestCache::default()),
            mcp_limiter: Arc::new(mcp::McpRateLimiter::from_env()),
            telemetry_limiter: Arc::new(TelemetryRateLimiter::new(
                TELEMETRY_MAX_REQUESTS_PER_WINDOW,
                Duration::from_secs(TELEMETRY_WINDOW_SECS),
            )),
            telemetry_write_lock: Arc::new(Mutex::new(())),
        })
    }

    /// Attaches a public source catalog JSON path served at `/api/v1/catalog/sources`.
    #[must_use]
    pub fn with_catalog(mut self, catalog_path: PathBuf) -> Self {
        self.catalog_path = Some(catalog_path);
        self
    }

    /// Attaches a validated runtime `ServerConfig` enforced on API routes and exposed at `/api/v1/config`.
    #[must_use]
    pub fn with_config(mut self, config: ServerConfig) -> Self {
        self.interactive = Arc::new(InteractiveStore::with_max_cached_runs(
            config.limits.max_cached_runs,
        ));
        self.config = Arc::new(config);
        self
    }

    /// Attaches an external basin context directory served at `/api/v1/context`.
    #[must_use]
    pub fn with_context_dir(mut self, context_dir: PathBuf) -> Self {
        self.context_dir = Some(context_dir);
        self
    }
}

#[derive(Debug, Serialize)]
struct HealthResponse {
    status: &'static str,
    schema_version: &'static str,
}

#[derive(Debug, Serialize)]
struct ErrorResponse {
    error: String,
}

#[derive(Debug, Deserialize)]
struct LangQuery {
    lang: Option<String>,
}

/// Builds the Axum router with all public ARUS JSON, binary frame, export, and HTML endpoints.
pub fn router(state: ApiState) -> Router {
    Router::new()
        .route("/", get(render_studio_html))
        .route("/robots.txt", get(serve_robots_txt))
        .route("/sitemap.xml", get(serve_sitemap_xml))
        .route("/site.webmanifest", get(serve_webmanifest))
        .route("/assets/og-card.png", get(serve_og_card_png))
        .route("/archive", get(render_index_html))
        .route("/sources", get(render_sources_html))
        .route("/assets/maplibre-gl.js", get(serve_maplibre_js))
        .route("/assets/maplibre-gl.css", get(serve_maplibre_css))
        .route("/assets/studio.js", get(serve_studio_js))
        .route("/assets/studio/{*file}", get(serve_studio_module_asset))
        .route("/assets/sim-worker.js", get(serve_sim_worker_js))
        .route("/assets/wasm/{file}", get(serve_wasm_asset))
        .route("/assets/studio.css", get(serve_studio_css))
        .route("/assets/fonts/inter-400.woff2", get(serve_font_inter_400))
        .route("/assets/fonts/inter-500.woff2", get(serve_font_inter_500))
        .route("/assets/fonts/inter-600.woff2", get(serve_font_inter_600))
        .route("/assets/fonts/jbmono-400.woff2", get(serve_font_jbmono_400))
        .route("/assets/fonts/jbmono-500.woff2", get(serve_font_jbmono_500))
        .route("/health", get(health))
        .route("/api/v1/config", get(get_config))
        .route("/api/v1/plan", post(post_execution_plan))
        .route("/api/v1/context", get(get_context))
        .route("/api/v1/boundaries", get(get_boundaries))
        .route("/api/v1/atlas/hydro", get(get_atlas_hydro))
        .route(
            "/api/v1/atlas/hydro.pmtiles",
            get(serve_atlas_hydro_pmtiles).head(serve_atlas_hydro_pmtiles),
        )
        .route(
            "/api/v1/atlas/catchments.pmtiles",
            get(serve_atlas_catchments_pmtiles).head(serve_atlas_catchments_pmtiles),
        )
        .route(
            "/api/v1/atlas/tiles/{archive}",
            get(serve_atlas_named_pmtiles).head(serve_atlas_named_pmtiles),
        )
        .route("/api/v1/atlas/query", get(get_atlas_query))
        .route("/api/v1/atlas/drainage", get(get_atlas_drainage))
        .route(
            "/api/river-atlas/engineering-dashboard",
            get(get_engineering_dashboard),
        )
        .route("/api/v1/live/basins", get(list_live_basins))
        .route("/api/v1/live/shelters", get(get_live_shelters))
        .route("/api/v1/live/rain-obs", get(get_live_rain_obs))
        .route("/api/v1/live/waterlevels", get(get_live_waterlevels))
        .route("/api/v1/live/river-stage-forecast", get(get_live_river_stage_forecast))
        .route("/api/v1/live/cross-section", get(get_live_cross_section))
        .route("/api/v1/live/waterbody", get(get_live_waterbody))
        .route("/api/v1/live/river-channels", get(get_live_river_channels))
        .route("/api/v1/live/ff1", get(get_live_ff1))
        .route("/api/v1/live/alerts", get(get_live_alerts))
        .route("/api/v1/weather/global/meta", get(get_weather_global_meta))
        .route("/api/v1/weather/global/synoptic", get(get_weather_global_synoptic))
        .route("/api/v1/weather/global/{step}", get(get_weather_global_step))
        .route("/api/v1/weather/regional/meta", get(get_weather_regional_meta))
        .route("/api/v1/weather/regional/{step}", get(get_weather_regional_step))
        .route("/api/v1/weather/point", get(get_weather_point))
        .route("/api/v1/live/{basin}/grid", get(get_live_basin_grid))
        .route(
            "/api/v1/live/{basin}/frames.bin",
            get(get_live_basin_frames_bin),
        )
        .route("/api/v1/catalog/sources", get(get_catalog_sources))
        .route("/api/v1/published", get(get_published))
        .route("/api/v1/runs", get(list_runs))
        .route("/api/v1/runs/{run_id}", get(get_run))
        .route("/api/v1/runs/{run_id}/outlook", get(get_run_outlook))
        .route("/api/v1/runs/{run_id}/grid", get(get_run_grid))
        .route("/api/v1/runs/{run_id}/frames.bin", get(get_run_frames_bin))
        .route(
            "/api/v1/runs/{run_id}/checkpoint.bin",
            get(get_run_checkpoint_bin),
        )
        .route(
            "/api/v1/runs/{run_id}/export/max-depth.asc",
            get(export_run_max_depth_asc),
        )
        .route(
            "/api/v1/runs/{run_id}/export/outlooks.csv",
            get(export_run_outlooks_csv),
        )
        .route("/api/v1/simulations", post(post_simulation))
        .route("/api/v1/compare", post(post_compare))
        .route(
            "/api/v1/river-network/extract",
            post(post_extract_river_network).layer(DefaultBodyLimit::max(16 * 1024 * 1024)),
        )
        .route(
            "/api/v1/river-network/run",
            post(post_run_river_network).layer(DefaultBodyLimit::max(32 * 1024 * 1024)),
        )
        .route(
            "/api/v1/jobs",
            get(list_jobs)
                .post(post_job)
                .layer(DefaultBodyLimit::max(32 * 1024 * 1024)),
        )
        .route("/api/v1/jobs/{job_id}", get(get_job))
        .route("/api/v1/jobs/{job_id}/cancel", post(cancel_job))
        .route(
            "/api/v1/basin-jobs",
            post(post_basin_job).layer(DefaultBodyLimit::max(MAX_JOB_BODY_BYTES)),
        )
        .route(
            "/api/v1/basin-jobs/{job_id}",
            get(get_basin_job).delete(delete_basin_job),
        )
        .route(
            "/api/v1/export/mp4",
            post(post_export_mp4).layer(DefaultBodyLimit::max(64 * 1024 * 1024)),
        )
        .route(
            "/api/v1/telemetry/error",
            post(post_client_error).layer(DefaultBodyLimit::max(4 * 1024)),
        )
        .route(
            "/mcp",
            post(mcp::handle_mcp_post)
                .options(mcp::handle_mcp_options)
                .layer(DefaultBodyLimit::max(64 * 1024)),
        )
        .route("/runs/{run_id}", get(render_run_html))
        .layer(DefaultBodyLimit::max(MAX_BODY_BYTES))
        .with_state(state)
}

async fn render_studio_html(
    State(state): State<ApiState>,
    Query(query): Query<LangQuery>,
) -> Html<String> {
    let locale = parse_locale(query.lang.as_deref());
    let mut seo = StudioSeoMetadata::default();
    if !state.config.instance_title.trim().is_empty() {
        seo.title = state.config.instance_title.clone();
    }
    if let Some(desc) = &state.config.meta_description {
        seo.description = desc.clone();
    }
    if let Some(kw) = &state.config.meta_keywords {
        seo.keywords = kw.clone();
    }
    seo.public_base_url = state.config.public_base_url.clone();
    Html(render_studio_page_html_with_seo(locale, &seo))
}

async fn serve_robots_txt(State(state): State<ApiState>) -> Response {
    let sitemap_line = state
        .config
        .public_base_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|b| format!("Sitemap: {}/sitemap.xml\n", b.trim_end_matches('/')))
        .unwrap_or_default();
    let body = format!("User-agent: *\nAllow: /\nDisallow: /api/\n{sitemap_line}");
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/plain; charset=utf-8")
        .header(header::CACHE_CONTROL, "public, max-age=3600")
        .body(Body::from(body))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

async fn serve_sitemap_xml(State(state): State<ApiState>) -> Response {
    let base = state
        .config
        .public_base_url
        .as_deref()
        .map(|s| s.trim().trim_end_matches('/'))
        .filter(|s| !s.is_empty())
        .unwrap_or("https://localhost");
    let xml = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <urlset xmlns=\"http://www.sitemaps.org/schemas/sitemap/0.9\">\n\
         <url><loc>{base}/</loc><changefreq>hourly</changefreq><priority>1.0</priority></url>\n\
         <url><loc>{base}/sources</loc><changefreq>daily</changefreq><priority>0.6</priority></url>\n\
         </urlset>\n"
    );
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/xml; charset=utf-8")
        .header(header::CACHE_CONTROL, "public, max-age=3600")
        .body(Body::from(xml))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

async fn serve_webmanifest(State(state): State<ApiState>) -> Response {
    let manifest = serde_json::json!({
        "name": state.config.instance_title,
        "short_name": "ARUS",
        "description": state.config.meta_description.as_deref().unwrap_or("Live flood outlook and 2D shallow-water flood simulation studio."),
        "start_url": "/",
        "display": "standalone",
        "background_color": "#f8fafc",
        "theme_color": "#0284c7",
        "icons": [
            { "src": "/assets/og-card.png", "sizes": "1200x630", "type": "image/png" }
        ]
    });
    Response::builder()
        .status(StatusCode::OK)
        .header(
            header::CONTENT_TYPE,
            "application/manifest+json; charset=utf-8",
        )
        .header(header::CACHE_CONTROL, "public, max-age=3600")
        .body(Body::from(manifest.to_string()))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

async fn serve_og_card_png(State(state): State<ApiState>) -> Response {
    if let Some(dir) = &state.context_dir {
        let candidates = [
            dir.join("og-card.png"),
            dir.parent()
                .map(|p| p.join("data/og-card.png"))
                .unwrap_or_default(),
        ];
        for path in candidates {
            if let Ok(bytes) = tokio::fs::read(&path).await {
                return Response::builder()
                    .status(StatusCode::OK)
                    .header(header::CONTENT_TYPE, "image/png")
                    .header(header::CACHE_CONTROL, "public, max-age=86400")
                    .body(Body::from(bytes))
                    .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
            }
        }
    }
    StatusCode::NOT_FOUND.into_response()
}

async fn serve_maplibre_js() -> Response {
    immutable_asset(
        "application/javascript; charset=utf-8",
        MAPLIBRE_JS.as_bytes(),
    )
}

async fn serve_maplibre_css() -> Response {
    immutable_asset("text/css; charset=utf-8", MAPLIBRE_CSS.as_bytes())
}

async fn serve_studio_js(headers: axum::http::HeaderMap) -> Response {
    revalidated_asset(
        "application/javascript; charset=utf-8",
        STUDIO_JS.as_bytes(),
        &headers,
    )
}

async fn serve_studio_module_asset(Path(file): Path<String>) -> Response {
    let Some((content_type, body)) = studio_module_asset(&file) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, content_type)
        .header(header::CACHE_CONTROL, "no-cache")
        .body(Body::from(body))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

async fn serve_sim_worker_js(headers: axum::http::HeaderMap) -> Response {
    revalidated_asset(
        "application/javascript; charset=utf-8",
        SIM_WORKER_JS.as_bytes(),
        &headers,
    )
}

async fn serve_wasm_asset(Path(file): Path<String>, headers: axum::http::HeaderMap) -> Response {
    let content_type = match file.as_str() {
        "arus_wasm_solver.js" => "application/javascript; charset=utf-8",
        "arus_wasm_solver_bg.wasm" => "application/wasm",
        _ => return StatusCode::NOT_FOUND.into_response(),
    };
    let base_dir = std::env::var_os("ARUS_WASM_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("apps/web/assets/wasm"));
    let path = base_dir.join(&file);
    match tokio::fs::read(&path).await {
        Ok(bytes) => revalidated_asset(content_type, &bytes, &headers),
        Err(_) => StatusCode::NOT_FOUND.into_response(),
    }
}

async fn serve_studio_css(headers: axum::http::HeaderMap) -> Response {
    revalidated_asset("text/css; charset=utf-8", STUDIO_CSS.as_bytes(), &headers)
}

async fn serve_font_inter_400() -> Response {
    immutable_asset("font/woff2", FONT_INTER_400)
}

async fn serve_font_inter_500() -> Response {
    immutable_asset("font/woff2", FONT_INTER_500)
}

async fn serve_font_inter_600() -> Response {
    immutable_asset("font/woff2", FONT_INTER_600)
}

async fn serve_font_jbmono_400() -> Response {
    immutable_asset("font/woff2", FONT_JBMONO_400)
}

async fn serve_font_jbmono_500() -> Response {
    immutable_asset("font/woff2", FONT_JBMONO_500)
}

fn fnv1a_etag(bytes: &[u8]) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    format!("\"{hash:016x}-{}\"", bytes.len())
}

fn revalidated_asset(
    content_type: &'static str,
    body: &[u8],
    req_headers: &axum::http::HeaderMap,
) -> Response {
    let etag = fnv1a_etag(body);
    if req_headers
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.trim() == etag)
    {
        return Response::builder()
            .status(StatusCode::NOT_MODIFIED)
            .header(header::ETAG, etag)
            .header(header::CACHE_CONTROL, "public, max-age=0, must-revalidate")
            .body(Body::empty())
            .unwrap_or_else(|_| StatusCode::NOT_MODIFIED.into_response());
    }
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, content_type)
        .header(header::ETAG, etag)
        .header(header::CACHE_CONTROL, "public, max-age=0, must-revalidate")
        .body(Body::from(body.to_vec()))
        .unwrap_or_else(|_| Response::new(Body::empty()))
}

fn immutable_asset(content_type: &'static str, body: &'static [u8]) -> Response {
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, content_type)
        .header(header::CACHE_CONTROL, "public, max-age=86400")
        .body(Body::from(body))
        .unwrap_or_else(|_| Response::new(Body::empty()))
}

fn interactive_limits(cfg: &ServerConfig) -> sim::ExecutionLimits {
    let mut lim = sim::ExecutionLimits::interactive();
    lim.max_cells = cfg.limits.max_interactive_cells.min(lim.max_cells);
    lim.timeout_secs = cfg.limits.sim_timeout_secs.clamp(5, lim.timeout_secs);
    lim
}

async fn post_simulation(
    State(state): State<ApiState>,
    headers: axum::http::HeaderMap,
    Json(request): Json<CreateSimulationRequest>,
) -> Result<(StatusCode, Json<SimulationSummaryResponse>), (StatusCode, Json<ErrorResponse>)> {
    check_simulation_access(&state, &headers)?;
    if request.ascii_dem.is_some() && !state.config.features.allow_byod_dem_upload {
        return Err(forbidden(
            "BYOD ASCII DEM upload is disabled on this server",
        ));
    }
    if !request.interventions.is_empty() && !state.config.features.allow_interventions {
        return Err(forbidden(
            "terrain interventions are disabled on this server",
        ));
    }
    let limits = interactive_limits(&state.config);
    let sim = state
        .interactive
        .run_simulation_with_limits(request, None, limits)
        .await
        .map_err(map_sim_error)?;
    Ok((StatusCode::CREATED, Json(sim.summary.clone())))
}

async fn post_compare(
    State(state): State<ApiState>,
    req: axum::extract::Request,
) -> Result<Json<CompareSimulationsResponse>, (StatusCode, Json<ErrorResponse>)> {
    check_simulation_access(&state, req.headers())?;
    if !state.config.features.allow_interventions {
        return Err(forbidden(
            "terrain interventions are disabled on this server",
        ));
    }
    let request: CreateSimulationRequest = read_json_body(req, MAX_BODY_BYTES).await?;
    if request.ascii_dem.is_some() && !state.config.features.allow_byod_dem_upload {
        return Err(forbidden(
            "BYOD ASCII DEM upload is disabled on this server",
        ));
    }
    if request.interventions.is_empty() && request.baseline_interventions.is_empty() {
        return Err((
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(ErrorResponse {
                error: "compare requires at least one terrain intervention".to_owned(),
            }),
        ));
    }
    let mut baseline_req = request.clone();
    baseline_req.interventions = request.baseline_interventions.clone();
    baseline_req.baseline_interventions.clear();
    let mut int_req = request;
    int_req.baseline_interventions.clear();
    let limits = interactive_limits(&state.config);
    let baseline = state
        .interactive
        .run_simulation_with_limits(baseline_req, None, limits)
        .await
        .map_err(map_sim_error)?;
    let intervention = state
        .interactive
        .run_simulation_with_limits(int_req, None, limits)
        .await
        .map_err(map_sim_error)?;

    let conservation_valid =
        baseline.summary.budget_assessment.passed && intervention.summary.budget_assessment.passed;
    let base_max = &baseline.series.envelope.max_depth_m;
    let int_max = &intervention.series.envelope.max_depth_m;
    let mut delta_max_depth_m = Vec::with_capacity(base_max.len());
    let mut improved_cells = 0_usize;
    let mut worsened_cells = 0_usize;
    let mut max_reduction_m = 0.0_f32;
    let mut max_worsening_m = 0.0_f32;

    for (&b, &i) in base_max.iter().zip(int_max.iter()) {
        let d = i - b;
        delta_max_depth_m.push(d);
        if d < -0.002 {
            improved_cells += 1;
            max_reduction_m = max_reduction_m.max(-d);
        } else if d > 0.002 {
            worsened_cells += 1;
            max_worsening_m = max_worsening_m.max(d);
        }
    }

    Ok(Json(CompareSimulationsResponse {
        baseline_run_id: baseline.summary.run_id.clone(),
        intervention_run_id: intervention.summary.run_id.clone(),
        conservation_valid,
        earthwork: intervention.summary.earthwork,
        improved_cells,
        worsened_cells,
        max_reduction_m,
        max_worsening_m,
        delta_max_depth_m,
    }))
}

/// Request payload for `POST /api/v1/river-network/extract`.
#[derive(Debug, Deserialize)]
pub struct ExtractRiverNetworkRequest {
    pub terrain: TerrainGrid,
    #[serde(default)]
    pub config: Option<HydraulicGeometryConfig>,
}

fn check_simulation_access(
    state: &ApiState,
    headers: &axum::http::HeaderMap,
) -> Result<(), (StatusCode, Json<ErrorResponse>)> {
    if state.config.features.allow_simulation || has_internal_token(headers) {
        Ok(())
    } else {
        Err(forbidden(
            "Interactive simulation is disabled on this server",
        ))
    }
}

async fn read_json_body<T: serde::de::DeserializeOwned>(
    req: axum::extract::Request,
    max_bytes: usize,
) -> Result<T, (StatusCode, Json<ErrorResponse>)> {
    let body = axum::body::to_bytes(req.into_body(), max_bytes)
        .await
        .map_err(|e| {
            (
                StatusCode::PAYLOAD_TOO_LARGE,
                Json(ErrorResponse {
                    error: format!("request body exceeds limit: {e}"),
                }),
            )
        })?;
    serde_json::from_slice(&body).map_err(|e| {
        (
            StatusCode::BAD_REQUEST,
            Json(ErrorResponse {
                error: format!("invalid JSON payload: {e}"),
            }),
        )
    })
}

async fn post_extract_river_network(
    State(state): State<ApiState>,
    req: axum::extract::Request,
) -> Result<Json<ExtractedRiverNetwork>, (StatusCode, Json<ErrorResponse>)> {
    // Reject unauthorized requests BEFORE buffering up to 16 MiB of JSON body.
    check_simulation_access(&state, req.headers())?;
    let request: ExtractRiverNetworkRequest =
        read_json_body(req, MAX_RIVER_NETWORK_EXTRACT_BODY_BYTES).await?;
    let cell_count = request.terrain.cells().len();
    if cell_count > crate::sim::MAX_JOB_CELLS {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(ErrorResponse {
                error: format!(
                    "terrain cell count {cell_count} exceeds limit {}",
                    crate::sim::MAX_JOB_CELLS
                ),
            }),
        ));
    }
    let permit = match tokio::time::timeout(
        Duration::from_secs(RIVER_NETWORK_PERMIT_WAIT_SECS),
        Arc::clone(&state.river_network_semaphore).acquire_owned(),
    )
    .await
    {
        Ok(Ok(permit)) => permit,
        Ok(Err(_)) => return Err(internal_error("river-network semaphore closed")),
        Err(_) => {
            return Err((
                StatusCode::SERVICE_UNAVAILABLE,
                Json(ErrorResponse {
                    error: "server busy: river-network worker capacity exhausted".to_owned(),
                }),
            ));
        }
    };
    let timeout_secs = state
        .config
        .limits
        .sim_timeout_secs
        .clamp(5, SIM_TIMEOUT_SECS);
    let cfg = request.config.unwrap_or_default();
    let handle = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        extract_river_network(&request.terrain, &cfg)
    });
    match tokio::time::timeout(Duration::from_secs(timeout_secs), handle).await {
        Ok(Ok(Ok(extracted))) => Ok(Json(extracted)),
        Ok(Ok(Err(e))) => Err((
            StatusCode::BAD_REQUEST,
            Json(ErrorResponse {
                error: e.to_string(),
            }),
        )),
        Ok(Err(e)) => Err(internal_error(format!(
            "river-network extract join error: {e}"
        ))),
        Err(_) => Err((
            StatusCode::GATEWAY_TIMEOUT,
            Json(ErrorResponse {
                error: format!("river-network extract timed out after {timeout_secs}s"),
            }),
        )),
    }
}

async fn post_run_river_network(
    State(state): State<ApiState>,
    req: axum::extract::Request,
) -> Result<Json<RiverNetworkReport>, (StatusCode, Json<ErrorResponse>)> {
    // Reject unauthorized requests BEFORE buffering up to 32 MiB of JSON body.
    check_simulation_access(&state, req.headers())?;
    let spec: RiverNetworkSpec = read_json_body(req, MAX_RIVER_NETWORK_RUN_BODY_BYTES).await?;
    let cell_count = spec.terrain.cells().len();
    if cell_count > crate::sim::MAX_INTERACTIVE_CELLS {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(ErrorResponse {
                error: format!(
                    "terrain cell count {cell_count} exceeds interactive limit {}",
                    crate::sim::MAX_INTERACTIVE_CELLS
                ),
            }),
        ));
    }
    let steps = spec.run_infiltration_m.len();
    if steps > MAX_RIVER_NETWORK_STEPS {
        return Err((
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(ErrorResponse {
                error: format!(
                    "run_infiltration_m length {steps} exceeds maximum {MAX_RIVER_NETWORK_STEPS}"
                ),
            }),
        ));
    }
    let total_reach_cells: usize = spec.network.branches.iter().map(|b| b.cells.len()).sum();
    let workload = total_reach_cells
        .max(spec.network.branches.len())
        .saturating_mul(steps);
    if workload > MAX_RIVER_NETWORK_WORKLOAD {
        return Err((
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(ErrorResponse {
                error: format!(
                    "river-network workload {workload} exceeds maximum {MAX_RIVER_NETWORK_WORKLOAD}"
                ),
            }),
        ));
    }
    let permit = match tokio::time::timeout(
        Duration::from_secs(RIVER_NETWORK_PERMIT_WAIT_SECS),
        Arc::clone(&state.river_network_semaphore).acquire_owned(),
    )
    .await
    {
        Ok(Ok(permit)) => permit,
        Ok(Err(_)) => return Err(internal_error("river-network semaphore closed")),
        Err(_) => {
            return Err((
                StatusCode::SERVICE_UNAVAILABLE,
                Json(ErrorResponse {
                    error: "server busy: river-network worker capacity exhausted".to_owned(),
                }),
            ));
        }
    };
    let timeout_secs = state
        .config
        .limits
        .sim_timeout_secs
        .clamp(5, SIM_TIMEOUT_SECS);
    let cancel = Arc::new(AtomicBool::new(false));
    let cancel_worker = Arc::clone(&cancel);
    let handle = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        run_river_network_cancellable(&spec, &cancel_worker)
    });
    match tokio::time::timeout(Duration::from_secs(timeout_secs), handle).await {
        Ok(Ok(Ok(report))) => Ok(Json(report)),
        Ok(Ok(Err(e))) => Err((
            StatusCode::BAD_REQUEST,
            Json(ErrorResponse {
                error: e.to_string(),
            }),
        )),
        Ok(Err(e)) => Err(internal_error(format!(
            "river-network run join error: {e}"
        ))),
        Err(_) => {
            cancel.store(true, Ordering::Relaxed);
            Err((
                StatusCode::GATEWAY_TIMEOUT,
                Json(ErrorResponse {
                    error: format!("river-network run timed out after {timeout_secs}s"),
                }),
            ))
        }
    }
}

async fn get_run_grid(
    State(state): State<ApiState>,
    Path(run_id): Path<String>,
) -> Result<Json<RunGridResponse>, (StatusCode, Json<ErrorResponse>)> {
    let sim = state
        .interactive
        .get(&run_id)
        .ok_or_else(|| not_found(format!("interactive grid for run {run_id} not found")))?;
    Ok(Json(RunGridResponse {
        run_id: sim.summary.run_id.clone(),
        classification: sim.summary.classification,
        initial_state_source: sim.summary.initial_state_source,
        approximation_policy: sim.summary.approximation_policy.clone(),
        fidelity_level: sim.summary.fidelity_level,
        terrain_provenance: sim.summary.terrain_provenance_detail.clone(),
        accepted_time_s: sim.summary.accepted_time_s,
        steps_taken: sim.summary.steps_taken,
        frame_count: sim.summary.frame_count,
        water_budget: sim.summary.water_budget,
        budget_assessment: sim.summary.budget_assessment.clone(),
        earthwork: sim.summary.earthwork,
        metadata: sim.series.metadata.clone(),
        envelope: sim.series.envelope.clone(),
        subgrid_wet_fraction: sim.subgrid_wet_fraction.clone(),
        subgrid_wse_m: sim.subgrid_wse_m.clone(),
    }))
}

async fn get_run_frames_bin(
    State(state): State<ApiState>,
    Path(run_id): Path<String>,
) -> Result<Response, (StatusCode, Json<ErrorResponse>)> {
    let sim = state
        .interactive
        .get(&run_id)
        .ok_or_else(|| not_found(format!("binary frames for run {run_id} not found")))?;
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/octet-stream")
        .body(Body::from(sim.frames_bin.clone()))
        .map_err(internal_error)
}

async fn get_run_checkpoint_bin(
    State(state): State<ApiState>,
    headers: axum::http::HeaderMap,
    Path(run_id): Path<String>,
) -> Result<Response, (StatusCode, Json<ErrorResponse>)> {
    if !state.config.features.allow_async_jobs && !has_internal_token(&headers) {
        return Err(forbidden(
            "binary checkpoints are disabled on this hosted deployment",
        ));
    }
    let sim = state
        .interactive
        .get(&run_id)
        .ok_or_else(|| not_found(format!("checkpoint for run {run_id} not found")))?;
    if sim.checkpoint_bin.is_empty() {
        return Err(not_found(format!(
            "binary checkpoint for run {run_id} unavailable"
        )));
    }
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/octet-stream")
        .body(Body::from(sim.checkpoint_bin.clone()))
        .map_err(internal_error)
}

async fn export_run_max_depth_asc(
    State(state): State<ApiState>,
    Path(run_id): Path<String>,
) -> Result<Response, (StatusCode, Json<ErrorResponse>)> {
    if !state.config.features.allow_gis_export {
        return Err(forbidden("GIS export is disabled on this server"));
    }
    let sim = state
        .interactive
        .get(&run_id)
        .ok_or_else(|| not_found(format!("run {run_id} not found for ASCII export")))?;
    let asc = export_max_depth_ascii(&sim).map_err(internal_error)?;
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/plain; charset=utf-8")
        .header(
            header::CONTENT_DISPOSITION,
            format!("attachment; filename=\"{run_id}-max-depth.asc\""),
        )
        .body(Body::from(asc))
        .map_err(internal_error)
}

async fn export_run_outlooks_csv(
    State(state): State<ApiState>,
    Path(run_id): Path<String>,
) -> Result<Response, (StatusCode, Json<ErrorResponse>)> {
    if !state.config.features.allow_gis_export {
        return Err(forbidden("GIS export is disabled on this server"));
    }
    let sim = state
        .interactive
        .get(&run_id)
        .ok_or_else(|| not_found(format!("run {run_id} not found for CSV export")))?;
    let csv = export_envelope_csv(&sim);
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/csv; charset=utf-8")
        .header(
            header::CONTENT_DISPOSITION,
            format!("attachment; filename=\"{run_id}-envelope.csv\""),
        )
        .body(Body::from(csv))
        .map_err(internal_error)
}

async fn post_export_mp4(
    State(state): State<ApiState>,
    req: axum::extract::Request,
) -> Result<Response, (StatusCode, Json<ErrorResponse>)> {
    // Reject disabled MP4 export BEFORE allocating up to 64 MiB of request body
    if !state.config.features.allow_mp4_export {
        return Err(forbidden(
            "server-side MP4 export is disabled on this server",
        ));
    }
    let body = axum::body::to_bytes(req.into_body(), 64 * 1024 * 1024)
        .await
        .map_err(|e| {
            (
                StatusCode::PAYLOAD_TOO_LARGE,
                Json(ErrorResponse {
                    error: format!("mp4 body too large: {e}"),
                }),
            )
        })?;
    let webm = body.to_vec();
    let mp4 = tokio::task::spawn_blocking(move || video::transcode_webm_bytes_to_mp4(&webm))
        .await
        .map_err(|e| internal_error(format!("mp4 export worker join failed: {e}")))?
        .map_err(|e| (StatusCode::BAD_REQUEST, Json(ErrorResponse { error: e })))?;
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "video/mp4")
        .header(
            header::CONTENT_DISPOSITION,
            "attachment; filename=\"arus-recording.mp4\"",
        )
        .body(Body::from(mp4))
        .map_err(internal_error)
}

fn map_sim_error((code, message): (u16, String)) -> (StatusCode, Json<ErrorResponse>) {
    let status = StatusCode::from_u16(code).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    (status, Json(ErrorResponse { error: message }))
}

async fn render_sources_html(
    State(state): State<ApiState>,
    Query(query): Query<LangQuery>,
) -> Result<Html<String>, (StatusCode, Json<ErrorResponse>)> {
    let Some(path) = state.catalog_path.as_deref() else {
        return Err(not_found(
            "no public source catalog is configured".to_owned(),
        ));
    };
    let catalog = Catalog::load(path).map_err(internal_error)?;
    let summaries: Vec<ApiSourceSummary> = catalog
        .sources
        .into_iter()
        .map(|s| ApiSourceSummary {
            id: s.id,
            title: s.title,
            provider: s.provider,
            access: access_label(s.access).to_owned(),
            data_class: data_class_label(s.data_class).to_owned(),
            license_name: s.license.name,
            coverage: s.coverage,
        })
        .collect();
    let locale = parse_locale(query.lang.as_deref());
    Ok(Html(render_sources_page_html(&summaries, locale)))
}

const fn access_label(access: AccessClass) -> &'static str {
    match access {
        AccessClass::Public => "public",
        AccessClass::PublicViewOnly => "public_view_only",
        AccessClass::Registration => "registration",
        AccessClass::RequestOnly => "request_only",
        AccessClass::Unknown => "unknown",
    }
}

const fn data_class_label(class: DataClass) -> &'static str {
    match class {
        DataClass::Observation => "observation",
        DataClass::SatelliteEstimate => "satellite_estimate",
        DataClass::Forecast => "forecast",
        DataClass::StitchedForecastHistory => "stitched_forecast_history",
        DataClass::Reanalysis => "reanalysis",
        DataClass::Terrain => "terrain",
        DataClass::Features => "features",
        DataClass::Imagery => "imagery",
        DataClass::GeneralGuidance => "general_guidance",
    }
}

async fn get_catalog_sources(
    State(state): State<ApiState>,
) -> Result<Response, (StatusCode, Json<ErrorResponse>)> {
    let Some(path) = state.catalog_path.as_deref() else {
        return Err(not_found(
            "no public source catalog is configured".to_owned(),
        ));
    };
    let catalog = Catalog::load(path).map_err(internal_error)?;
    let body = serde_json::to_vec(&catalog).map_err(internal_error)?;
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::CACHE_CONTROL, "public, max-age=300")
        .body(Body::from(body))
        .map_err(internal_error)
}

async fn render_index_html(
    State(state): State<ApiState>,
    Query(query): Query<LangQuery>,
) -> Result<Html<String>, (StatusCode, Json<ErrorResponse>)> {
    let store = RunStore::new(&state.archive);
    let index = store.load_index().map_err(internal_error)?;
    let published = store.load_published().map_err(internal_error)?;
    let locale = parse_locale(query.lang.as_deref());
    let html = render_index_page_html(
        &index.run_ids,
        index.latest_run_id.as_deref(),
        published.as_ref().map(|p| p.run_id.as_str()),
        locale,
    );
    Ok(Html(html))
}

fn parse_locale(lang: Option<&str>) -> Locale {
    match lang {
        Some("bm" | "ms") => Locale::BahasaMalaysia,
        _ => Locale::English,
    }
}

async fn get_published(
    State(state): State<ApiState>,
) -> Result<Json<PublishedPointer>, (StatusCode, Json<ErrorResponse>)> {
    let store = RunStore::new(&state.archive);
    match store.load_published().map_err(internal_error)? {
        Some(pointer) => Ok(Json(pointer)),
        None => Err(not_found(
            "no operational forecast is currently published".to_owned(),
        )),
    }
}

async fn health() -> Json<HealthResponse> {
    Json(HealthResponse {
        status: "ok",
        schema_version: API_SCHEMA_VERSION,
    })
}

async fn list_runs(
    State(state): State<ApiState>,
) -> Result<Json<RunIndex>, (StatusCode, Json<ErrorResponse>)> {
    let store = RunStore::new(&state.archive);
    let index = store.load_index().map_err(internal_error)?;
    Ok(Json(index))
}

async fn get_run(
    State(state): State<ApiState>,
    Path(run_id): Path<String>,
) -> Result<Json<RunRecord>, (StatusCode, Json<ErrorResponse>)> {
    let store = RunStore::new(&state.archive);
    let record = store.get_run(&run_id).map_err(internal_error)?;
    match record {
        Some(record) => Ok(Json(record)),
        None => Err(not_found(format!("run {run_id} not found"))),
    }
}

async fn get_run_outlook(
    State(state): State<ApiState>,
    Path(run_id): Path<String>,
) -> Result<Json<Vec<ApiLocationOutlook>>, (StatusCode, Json<ErrorResponse>)> {
    let store = RunStore::new(&state.archive);
    let Some(record) = store.get_run(&run_id).map_err(internal_error)? else {
        return Err(not_found(format!("run {run_id} not found")));
    };
    let Some(blob) = record.outlook_blob else {
        return Err(not_found(format!("run {run_id} has no persisted outlook")));
    };
    let bytes = state
        .archive
        .read_blob(&blob.sha256)
        .map_err(internal_error)?;
    let outlooks: Vec<ApiLocationOutlook> =
        serde_json::from_slice(&bytes).map_err(internal_error)?;
    Ok(Json(outlooks))
}

async fn render_run_html(
    State(state): State<ApiState>,
    Path(run_id): Path<String>,
    Query(query): Query<LangQuery>,
) -> Result<Html<String>, (StatusCode, Json<ErrorResponse>)> {
    let store = RunStore::new(&state.archive);
    let Some(record) = store.get_run(&run_id).map_err(internal_error)? else {
        return Err(not_found(format!("run {run_id} not found")));
    };
    let Some(blob) = record.outlook_blob else {
        return Err(not_found(format!("run {run_id} has no persisted outlook")));
    };
    let bytes = state
        .archive
        .read_blob(&blob.sha256)
        .map_err(internal_error)?;
    let outlooks: Vec<ApiLocationOutlook> =
        serde_json::from_slice(&bytes).map_err(internal_error)?;
    let locale = parse_locale(query.lang.as_deref());
    Ok(Html(render_run_page_html(&run_id, &outlooks, locale)))
}

#[derive(Debug, Deserialize)]
struct ContextQuery {
    basin: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ClientErrorPayload {
    kind: String,
    message: String,
    #[serde(default)]
    source: Option<String>,
    #[serde(default)]
    profile: Option<String>,
    #[serde(default)]
    engine: Option<String>,
}

async fn post_client_error(
    State(state): State<ApiState>,
    Json(payload): Json<ClientErrorPayload>,
) -> StatusCode {
    if !state.telemetry_limiter.try_acquire() {
        return StatusCode::TOO_MANY_REQUESTS;
    }
    let ts = time::OffsetDateTime::now_utc()
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_default();
    let entry = serde_json::json!({
        "ts": ts,
        "kind": payload.kind.chars().take(48).collect::<String>(),
        "message": payload.message.chars().take(500).collect::<String>(),
        "source": payload.source.map(|s| s.chars().take(160).collect::<String>()),
        "profile": payload.profile.map(|s| s.chars().take(24).collect::<String>()),
        "engine": payload.engine.map(|s| s.chars().take(32).collect::<String>()),
    });
    let log_path = state.archive.root().join("client-errors.jsonl");
    let write_lock = Arc::clone(&state.telemetry_write_lock);
    let line = format!("{entry}\n");
    let _ = tokio::task::spawn_blocking(move || {
        let _guard = write_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        append_telemetry_line(&log_path, &line, TELEMETRY_MAX_LOG_BYTES);
    })
    .await;
    StatusCode::NO_CONTENT
}

async fn get_config(State(state): State<ApiState>) -> Response {
    let body = serde_json::to_vec(&*state.config).unwrap_or_default();
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::CACHE_CONTROL, "public, max-age=300")
        .body(Body::from(body))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

async fn get_boundaries(State(state): State<ApiState>) -> Response {
    let Some(dir) = state.context_dir.clone() else {
        return Json(serde_json::json!({ "type": "FeatureCollection", "features": [] }))
            .into_response();
    };
    let boundaries_dir = dir.join("boundaries");
    let features = tokio::task::spawn_blocking(move || {
        let mut all: Vec<serde_json::Value> = Vec::new();
        let Ok(entries) = std::fs::read_dir(&boundaries_dir) else {
            return all;
        };
        let mut paths: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("geojson"))
            .collect();
        paths.sort();
        for path in paths {
            if let Ok(bytes) = std::fs::read(&path)
                && let Ok(val) = serde_json::from_slice::<serde_json::Value>(&bytes)
                && let Some(arr) = val.get("features").and_then(|f| f.as_array())
            {
                all.extend(arr.iter().cloned());
            }
        }
        all
    })
    .await
    .unwrap_or_default();
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::CACHE_CONTROL, "public, max-age=3600")
        .body(Body::from(
            serde_json::json!({ "type": "FeatureCollection", "features": features }).to_string(),
        ))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

pub(crate) fn env_flag_enabled(name: &str) -> bool {
    std::env::var(name)
        .map(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on"))
        .unwrap_or(false)
}

pub(crate) fn live_f1_basin_allowed(basin: &str) -> bool {
    if !env_flag_enabled("ARUS_HIDE_LIVE_F1") {
        return true;
    }
    if let Ok(allow) = std::env::var("ARUS_LIVE_F1_ALLOWLIST") {
        return allow
            .split(',')
            .map(str::trim)
            .any(|item| !item.is_empty() && item == basin);
    }
    false
}

async fn list_live_basins(State(state): State<ApiState>) -> Response {
    let Some(dir) = state.context_dir.clone() else {
        return Json(serde_json::json!({ "basins": [], "meta": [] })).into_response();
    };
    let live_dir = dir.join("live");
    let (basins, meta) = tokio::task::spawn_blocking(move || {
        let mut out = Vec::new();
        let mut meta_out = Vec::new();
        if let Ok(entries) = std::fs::read_dir(&live_dir) {
            for entry in entries.flatten() {
                if let Some(name) = entry.file_name().to_str()
                    && context::validate_basin_id(name).is_ok()
                    && live_f1_basin_allowed(name)
                    && entry.path().join("grid.json").is_file()
                    && entry.path().join("frames.bin").is_file()
                {
                    let mut bounds: Option<[f64; 4]> = None;
                    let mut dx_m: Option<f64> = None;
                    let mut cols: Option<u32> = None;
                    let mut rows: Option<u32> = None;
                    let mut explicit_tier: Option<String> = None;
                    let mut peak_depth_m: f64 = 0.0;
                    if let Ok(raw) = std::fs::read_to_string(entry.path().join("grid.json"))
                        && let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw)
                    {
                        explicit_tier = val.get("tier").and_then(|v| v.as_str()).map(str::to_owned);
                        if let Some(arr) = val
                            .get("envelope")
                            .and_then(|e| e.get("max_depth_m"))
                            .and_then(|d| d.as_array())
                        {
                            peak_depth_m = arr
                                .iter()
                                .filter_map(|v| v.as_f64())
                                .filter(|v| v.is_finite())
                                .fold(0.0_f64, f64::max);
                        }
                        if let Some(m) = val.get("metadata") {
                            dx_m = m.get("dx_m").and_then(|v| v.as_f64());
                            cols = m
                                .get("cols")
                                .and_then(|v| v.as_u64())
                                .and_then(|v| u32::try_from(v).ok());
                            rows = m
                                .get("rows")
                                .and_then(|v| v.as_u64())
                                .and_then(|v| u32::try_from(v).ok());
                            if let Some(arr) = m.get("wgs84_bounds").and_then(|b| b.as_array())
                                && arr.len() == 4
                                && let (Some(w), Some(s), Some(e), Some(n)) = (
                                    arr[0].as_f64(),
                                    arr[1].as_f64(),
                                    arr[2].as_f64(),
                                    arr[3].as_f64(),
                                )
                            {
                                bounds = Some([w, s, e, n]);
                            }
                        }
                    }
                    let tier = explicit_tier.unwrap_or_else(|| {
                        if dx_m.is_some_and(|d| d <= 100.0) {
                            "urban-2d".to_owned()
                        } else {
                            "regional".to_owned()
                        }
                    });
                    let has_context = dir.join(format!("{name}.json")).is_file();
                    out.push(name.to_owned());
                    meta_out.push(serde_json::json!({
                        "id": name,
                        "wgs84_bounds": bounds,
                        "dx_m": dx_m,
                        "cols": cols,
                        "rows": rows,
                        "tier": tier,
                        "has_context": has_context,
                        "peak_depth_m": (peak_depth_m * 1000.0).round() / 1000.0,
                    }));
                }
            }
        }
        out.sort();
        meta_out.sort_by(|a, b| {
            a.get("id")
                .and_then(|v| v.as_str())
                .cmp(&b.get("id").and_then(|v| v.as_str()))
        });
        (out, meta_out)
    })
    .await
    .unwrap_or_default();
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::CACHE_CONTROL, "public, max-age=120")
        .body(Body::from(
            serde_json::json!({ "basins": basins, "meta": meta }).to_string(),
        ))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

async fn get_live_shelters(State(state): State<ApiState>) -> Response {
    let Some(dir) = state.context_dir.clone() else {
        return Json(serde_json::json!({ "points": [] })).into_response();
    };
    let bytes = tokio::task::spawn_blocking(move || {
        let direct = dir.join("shelters-live.json");
        if direct.is_file() {
            return std::fs::read(&direct).ok();
        }
        if let Some(parent) = dir.parent() {
            let sibling = parent.join("data").join("shelters-live.json");
            if sibling.is_file() {
                return std::fs::read(&sibling).ok();
            }
        }
        None
    })
    .await
    .ok()
    .flatten();
    let body = bytes.unwrap_or_else(|| br#"{"points":[]}"#.to_vec());
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::CACHE_CONTROL, "public, max-age=120")
        .body(Body::from(body))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

async fn get_live_rain_obs(State(state): State<ApiState>) -> Response {
    let Some(dir) = state.context_dir.clone() else {
        return Json(serde_json::json!({ "points": [] })).into_response();
    };
    let bytes = tokio::task::spawn_blocking(move || {
        let direct = dir.join("rain-obs-live.json");
        if direct.is_file() {
            return std::fs::read(&direct).ok();
        }
        if let Some(parent) = dir.parent() {
            let sibling = parent.join("data").join("rain-obs-live.json");
            if sibling.is_file() {
                return std::fs::read(&sibling).ok();
            }
        }
        None
    })
    .await
    .ok()
    .flatten();
    let body = bytes.unwrap_or_else(|| br#"{"points":[]}"#.to_vec());
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::CACHE_CONTROL, "public, max-age=120")
        .body(Body::from(body))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

async fn get_live_ff1(State(state): State<ApiState>) -> Response {
    if env_flag_enabled("ARUS_HIDE_LIVE_FF1") {
        return Json(serde_json::json!({ "patches": [] })).into_response();
    }
    let Some(dir) = state.context_dir.clone() else {
        return Json(serde_json::json!({ "patches": [] })).into_response();
    };
    let bytes = tokio::task::spawn_blocking(move || {
        let direct = dir.join("ff1-live.json");
        if direct.is_file() {
            return std::fs::read(&direct).ok();
        }
        if let Some(parent) = dir.parent() {
            let sibling = parent.join("data").join("ff1-live.json");
            if sibling.is_file() {
                return std::fs::read(&sibling).ok();
            }
        }
        None
    })
    .await
    .ok()
    .flatten();
    let body = bytes.unwrap_or_else(|| br#"{"patches":[]}"#.to_vec());
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::CACHE_CONTROL, "public, max-age=120")
        .body(Body::from(body))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

fn etag_matches_if_none_match(header_val: &str, etag: &str) -> bool {
    header_val
        .split(',')
        .map(str::trim)
        .any(|candidate| candidate == etag || candidate == "*")
}

async fn get_atlas_hydro(
    State(state): State<ApiState>,
    headers: axum::http::HeaderMap,
) -> Response {
    let Some(dir) = state.context_dir.clone() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let inm = headers
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);

    enum AtlasHydroOutcome {
        Missing,
        NotModified(String),
        Found { etag: String, bytes: Vec<u8> },
    }

    let outcome = tokio::task::spawn_blocking(move || -> AtlasHydroOutcome {
        let Some(path) = resolve_data_file(&dir, "river-atlas/compiled/hydro-corridors.geojson") else {
            return AtlasHydroOutcome::Missing;
        };
        let Ok(meta) = std::fs::metadata(&path) else {
            return AtlasHydroOutcome::Missing;
        };
        let mtime = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| (d.as_secs(), d.subsec_nanos()))
            .unwrap_or((0, 0));
        let etag = format!("W/\"{:x}-{:x}-{:x}\"", meta.len(), mtime.0, mtime.1);
        if let Some(ref client_etag) = inm {
            if etag_matches_if_none_match(client_etag, &etag) {
                return AtlasHydroOutcome::NotModified(etag);
            }
        }
        match std::fs::read(&path) {
            Ok(bytes) => AtlasHydroOutcome::Found { etag, bytes },
            Err(_) => AtlasHydroOutcome::Missing,
        }
    })
    .await
    .unwrap_or(AtlasHydroOutcome::Missing);

    match outcome {
        AtlasHydroOutcome::Missing => StatusCode::NOT_FOUND.into_response(),
        AtlasHydroOutcome::NotModified(etag) => Response::builder()
            .status(StatusCode::NOT_MODIFIED)
            .header(header::ETAG, etag)
            .header(header::CACHE_CONTROL, "public, max-age=300")
            .body(Body::empty())
            .unwrap_or_else(|_| StatusCode::NOT_MODIFIED.into_response()),
        AtlasHydroOutcome::Found { etag, bytes } => Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "application/geo+json")
            .header(header::ETAG, etag)
            .header(header::CACHE_CONTROL, "public, max-age=300")
            .body(Body::from(bytes))
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response()),
    }
}

#[derive(Deserialize)]
struct AtlasQueryParams {
    lat: f64,
    lon: f64,
}

struct AtlasHydroFeatureEntry {
    is_corridor: bool,
    bbox: [f64; 4], // [min_lon, min_lat, max_lon, max_lat]
    rings: Vec<Vec<[f64; 2]>>,
    line: Vec<[f64; 2]>,
    river_id: Option<serde_json::Value>,
    reach_id: Option<serde_json::Value>,
    river_name: Option<String>,
    width_m: Option<f64>,
    provenance: String,
}

fn provenance_rank(prov: &str) -> u8 {
    let p = prov.to_ascii_lowercase();
    if p.contains("measured") {
        0
    } else if p.contains("derived") || p.contains("prior") {
        1
    } else {
        2
    }
}

struct CachedAtlasHydroIndex {
    path: PathBuf,
    mtime: std::time::SystemTime,
    len: u64,
    entries: Vec<AtlasHydroFeatureEntry>,
    grid: std::collections::HashMap<(i32, i32), Vec<usize>>,
    lines_by_reach: std::collections::HashMap<String, Vec<usize>>,
}

fn reach_key(val: &Option<serde_json::Value>) -> Option<String> {
    match val.as_ref()? {
        serde_json::Value::Null => None,
        serde_json::Value::String(s) if !s.is_empty() => Some(s.clone()),
        serde_json::Value::String(_) => None,
        other => Some(other.to_string()),
    }
}

static ATLAS_HYDRO_QUERY_CACHE: std::sync::OnceLock<
    std::sync::RwLock<Option<CachedAtlasHydroIndex>>,
> = std::sync::OnceLock::new();

fn atlas_cell_key(lon: f64, lat: f64) -> (i32, i32) {
    ((lon * 10.0).floor() as i32, (lat * 10.0).floor() as i32)
}

fn point_in_f64_ring(lon: f64, lat: f64, ring: &[[f64; 2]]) -> bool {
    let n = ring.len();
    if n < 3 {
        return false;
    }
    let mut inside = false;
    let mut j = n - 1;
    for i in 0..n {
        let (xi, yi) = (ring[i][0], ring[i][1]);
        let (xj, yj) = (ring[j][0], ring[j][1]);
        let denom = yj - yi;
        if ((yi > lat) != (yj > lat))
            && denom.abs() > 1e-18
            && (lon < (xj - xi) * (lat - yi) / denom + xi)
        {
            inside = !inside;
        }
        j = i;
    }
    inside
}

/// Projects `(lon, lat)` onto a polyline in local metric coordinates.
/// Returns `(distance_m, chainage_m, total_length_m, bank_side)` where `bank_side` is
/// `"left"`, `"right"`, or `"centerline"` relative to the downstream tangent `a -> b`.
fn project_point_onto_polyline_m(
    lon: f64,
    lat: f64,
    line: &[[f64; 2]],
) -> Option<(f64, f64, f64, &'static str)> {
    if line.len() < 2 {
        return None;
    }
    let cos_lat = lat.to_radians().cos().max(0.05);
    let m_per_deg_lat = 111_320.0_f64;
    let m_per_deg_lon = 111_320.0_f64 * cos_lat;

    let mut cum_len = 0.0_f64;
    let mut best_dist = f64::INFINITY;
    let mut best_chainage = 0.0_f64;
    let mut best_bank = "centerline";

    for seg in line.windows(2) {
        let a = seg[0];
        let b = seg[1];
        let ax = (a[0] - lon) * m_per_deg_lon;
        let ay = (a[1] - lat) * m_per_deg_lat;
        let bx = (b[0] - lon) * m_per_deg_lon;
        let by = (b[1] - lat) * m_per_deg_lat;
        let dx = bx - ax;
        let dy = by - ay;
        let len_sq = dx * dx + dy * dy;
        let seg_len = len_sq.sqrt();
        let t = if len_sq > 1e-12 {
            (-(ax * dx + ay * dy) / len_sq).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let px = ax + t * dx;
        let py = ay + t * dy;
        let dist = px.hypot(py);
        if dist < best_dist {
            best_dist = dist;
            best_chainage = cum_len + t * seg_len;
            // Point relative to `a` is `(-ax, -ay)`. Cross `(b - a) × (p - a)`.
            let cross = dx * (-ay) - dy * (-ax);
            best_bank = if dist < 1e-3 || cross.abs() < 1e-6 {
                "centerline"
            } else if cross > 0.0 {
                "left"
            } else {
                "right"
            };
        }
        cum_len += seg_len;
    }

    if best_dist.is_finite() {
        Some((best_dist, best_chainage, cum_len, best_bank))
    } else {
        None
    }
}

fn point_to_segment_dist_m(lon: f64, lat: f64, a: [f64; 2], b: [f64; 2]) -> f64 {
    let cos_lat = lat.to_radians().cos().max(0.05);
    let m_per_deg_lat = 111_320.0_f64;
    let m_per_deg_lon = 111_320.0_f64 * cos_lat;
    let ax = (a[0] - lon) * m_per_deg_lon;
    let ay = (a[1] - lat) * m_per_deg_lat;
    let bx = (b[0] - lon) * m_per_deg_lon;
    let by = (b[1] - lat) * m_per_deg_lat;
    let dx = bx - ax;
    let dy = by - ay;
    let len_sq = dx * dx + dy * dy;
    let t = if len_sq > 1e-12 {
        (-(ax * dx + ay * dy) / len_sq).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let px = ax + t * dx;
    let py = ay + t * dy;
    (px * px + py * py).sqrt()
}

fn parse_coords_f64(val: &serde_json::Value) -> Vec<[f64; 2]> {
    val.as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|pt| {
                    let p = pt.as_array()?;
                    if p.len() >= 2 {
                        Some([p[0].as_f64()?, p[1].as_f64()?])
                    } else {
                        None
                    }
                })
                .collect()
        })
        .unwrap_or_default()
}

fn build_atlas_hydro_index(
    path: PathBuf,
    mtime: std::time::SystemTime,
    len: u64,
) -> Option<CachedAtlasHydroIndex> {
    let bytes = std::fs::read(&path).ok()?;
    let root: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    let feats = root.get("features")?.as_array()?;
    let mut entries = Vec::with_capacity(feats.len());
    let mut grid: std::collections::HashMap<(i32, i32), Vec<usize>> =
        std::collections::HashMap::new();
    let mut lines_by_reach: std::collections::HashMap<String, Vec<usize>> =
        std::collections::HashMap::new();

    for f in feats {
        let props = f.get("properties");
        let ftype = props
            .and_then(|p| p.get("feature_type"))
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let geom = match f.get("geometry") {
            Some(g) => g,
            None => continue,
        };
        let gtype = geom.get("type").and_then(|v| v.as_str()).unwrap_or("");
        let coords = match geom.get("coordinates") {
            Some(c) => c,
            None => continue,
        };

        let mut rings: Vec<Vec<[f64; 2]>> = Vec::new();
        let mut line: Vec<[f64; 2]> = Vec::new();
        let is_corridor = ftype == "corridor" || gtype == "Polygon";
        if is_corridor && gtype == "Polygon" {
            if let Some(raw_rings) = coords.as_array() {
                for r in raw_rings {
                    let parsed = parse_coords_f64(r);
                    if parsed.len() >= 3 {
                        rings.push(parsed);
                    }
                }
            }
            if rings.is_empty() {
                continue;
            }
        } else if gtype == "LineString" {
            line = parse_coords_f64(coords);
            if line.len() < 2 {
                continue;
            }
        } else {
            continue;
        }

        let mut min_lon = f64::INFINITY;
        let mut min_lat = f64::INFINITY;
        let mut max_lon = f64::NEG_INFINITY;
        let mut max_lat = f64::NEG_INFINITY;
        let iter_pts = rings
            .first()
            .map(Vec::as_slice)
            .unwrap_or(line.as_slice());
        for pt in iter_pts {
            min_lon = min_lon.min(pt[0]);
            min_lat = min_lat.min(pt[1]);
            max_lon = max_lon.max(pt[0]);
            max_lat = max_lat.max(pt[1]);
        }
        if !min_lon.is_finite() {
            continue;
        }

        let idx = entries.len();
        let reach_id = props.and_then(|p| p.get("reach_id")).cloned();
        if !is_corridor {
            if let Some(rk) = reach_key(&reach_id) {
                lines_by_reach.entry(rk).or_default().push(idx);
            }
        }
        entries.push(AtlasHydroFeatureEntry {
            is_corridor,
            bbox: [min_lon, min_lat, max_lon, max_lat],
            rings,
            line,
            river_id: props.and_then(|p| p.get("river_id")).cloned(),
            reach_id,
            river_name: props
                .and_then(|p| p.get("river_name"))
                .and_then(|v| v.as_str())
                .map(str::to_owned),
            width_m: props
                .and_then(|p| p.get("width_m"))
                .and_then(|v| v.as_f64()),
            provenance: props
                .and_then(|p| p.get("provenance"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_owned(),
        });

        let (gx0, gy0) = atlas_cell_key(min_lon, min_lat);
        let (gx1, gy1) = atlas_cell_key(max_lon, max_lat);
        for gx in gx0..=gx1 {
            for gy in gy0..=gy1 {
                grid.entry((gx, gy)).or_default().push(idx);
            }
        }
    }

    Some(CachedAtlasHydroIndex {
        path,
        mtime,
        len,
        entries,
        grid,
        lines_by_reach,
    })
}

fn query_atlas_index(
    idx: &CachedAtlasHydroIndex,
    lat: f64,
    lon: f64,
) -> serde_json::Value {
    let (cgx, cgy) = atlas_cell_key(lon, lat);
    let mut best_corridor: Option<(
        (f64, f64, u8, f64, String),
        &AtlasHydroFeatureEntry,
    )> = None;
    let mut best_line: Option<(&AtlasHydroFeatureEntry, f64)> = None;
    let mut seen = std::collections::HashSet::new();

    for gx in (cgx - 1)..=(cgx + 1) {
        for gy in (cgy - 1)..=(cgy + 1) {
            let Some(bucket) = idx.grid.get(&(gx, gy)) else {
                continue;
            };
            for &ei in bucket {
                if !seen.insert(ei) {
                    continue;
                }
                let entry = &idx.entries[ei];
                if entry.is_corridor {
                    let [w, s, e, n] = entry.bbox;
                    if lon < w || lon > e || lat < s || lat > n {
                        continue;
                    }
                    let in_outer = point_in_f64_ring(lon, lat, &entry.rings[0]);
                    let in_hole = entry.rings[1..]
                        .iter()
                        .any(|hole| point_in_f64_ring(lon, lat, hole));
                    if in_outer && !in_hole {
                        let d_edge = entry.rings[0]
                            .windows(2)
                            .map(|seg| point_to_segment_dist_m(lon, lat, seg[0], seg[1]))
                            .fold(f64::INFINITY, f64::min);
                        let cl_dist = reach_key(&entry.reach_id)
                            .and_then(|rk| idx.lines_by_reach.get(&rk))
                            .map(|line_idxs| {
                                line_idxs
                                    .iter()
                                    .flat_map(|&li| idx.entries[li].line.windows(2))
                                    .map(|seg| point_to_segment_dist_m(lon, lat, seg[0], seg[1]))
                                    .fold(f64::INFINITY, f64::min)
                            })
                            .unwrap_or(f64::INFINITY);
                        let rk_str = reach_key(&entry.reach_id).unwrap_or_default();
                        let width_neg = -entry.width_m.unwrap_or(0.0);
                        let rank = (
                            cl_dist,
                            d_edge,
                            provenance_rank(&entry.provenance),
                            width_neg,
                            rk_str,
                        );
                        let is_better = match &best_corridor {
                            None => true,
                            Some((cur, _)) => {
                                rank.0
                                    .total_cmp(&cur.0)
                                    .then_with(|| rank.1.total_cmp(&cur.1))
                                    .then_with(|| rank.2.cmp(&cur.2))
                                    .then_with(|| rank.3.total_cmp(&cur.3))
                                    .then_with(|| rank.4.cmp(&cur.4))
                                    .is_lt()
                            }
                        };
                        if is_better {
                            best_corridor = Some((rank, entry));
                        }
                    }
                } else {
                    let [w, s, e, n] = entry.bbox;
                    // Quick bbox pad (~10 km) before segment distance scan
                    if lon < w - 0.09 || lon > e + 0.09 || lat < s - 0.09 || lat > n + 0.09 {
                        continue;
                    }
                    let d = entry
                        .line
                        .windows(2)
                        .map(|seg| point_to_segment_dist_m(lon, lat, seg[0], seg[1]))
                        .fold(f64::INFINITY, f64::min);
                    if d < best_line.map(|(_, bd)| bd).unwrap_or(f64::INFINITY) {
                        best_line = Some((entry, d));
                    }
                }
            }
        }
    }

    if let Some((_, c)) = best_corridor {
        // Project specifically onto centerlines belonging to the containing reach.
        // Never substitute a neighbor reach's distance or a synthetic 0.0 when absent.
        let proj = reach_key(&c.reach_id)
            .and_then(|rk| idx.lines_by_reach.get(&rk))
            .and_then(|line_idxs| {
                let mut best_p: Option<(f64, f64, f64, &'static str)> = None;
                for &li in line_idxs {
                    if let Some(p) = project_point_onto_polyline_m(lon, lat, &idx.entries[li].line)
                        && p.0 < best_p.map(|bp| bp.0).unwrap_or(f64::INFINITY)
                    {
                        best_p = Some(p);
                    }
                }
                best_p
            });
        let (dist_m, chainage_m, total_length_m, bank_side) = match proj {
            Some((d, ch, tot, bs)) => (
                Some((d * 100.0).round() / 100.0),
                Some((ch * 100.0).round() / 100.0),
                Some((tot * 100.0).round() / 100.0),
                Some(bs),
            ),
            None => (None, None, None, None),
        };
        return serde_json::json!({
            "found": true,
            "in_corridor": true,
            "river_id": c.river_id,
            "reach_id": c.reach_id,
            "river_name": c.river_name,
            "width_m": c.width_m,
            "distance_m": dist_m,
            "chainage_m": chainage_m,
            "total_length_m": total_length_m,
            "bank_side": bank_side,
        });
    }

    if let Some((l, d)) = best_line {
        if d <= 500.0 {
            let proj = project_point_onto_polyline_m(lon, lat, &l.line);
            let (chainage_m, total_length_m, bank_side) = match proj {
                Some((_, ch, tot, bs)) => (
                    Some((ch * 100.0).round() / 100.0),
                    Some((tot * 100.0).round() / 100.0),
                    Some(bs),
                ),
                None => (None, None, None),
            };
            return serde_json::json!({
                "found": true,
                "in_corridor": false,
                "river_id": l.river_id,
                "reach_id": l.reach_id,
                "river_name": l.river_name,
                "width_m": l.width_m,
                "distance_m": (d * 100.0).round() / 100.0,
                "chainage_m": chainage_m,
                "total_length_m": total_length_m,
                "bank_side": bank_side,
            });
        }
    }

    serde_json::json!({
        "found": false,
        "in_corridor": false,
        "river_id": null,
        "reach_id": null,
        "river_name": null,
        "width_m": null,
        "distance_m": best_line.map(|(_, d)| (d * 100.0).round() / 100.0),
        "chainage_m": null,
        "total_length_m": null,
        "bank_side": null,
    })
}

/// Synchronously queries the mtime+size-cached Atlas hydro corridor index for `(lat, lon)`.
pub(crate) fn query_atlas_hydro_at(
    dir: &std::path::Path,
    lat: f64,
    lon: f64,
) -> Option<serde_json::Value> {
    let path = resolve_release_or_flat(
        dir,
        "geometry/atlas-query-index.geojson",
        "river-atlas/compiled/atlas-query-index.geojson",
    )
    .or_else(|| {
        resolve_release_or_flat(
            dir,
            "geometry/hydro-corridors.geojson",
            "river-atlas/compiled/hydro-corridors.geojson",
        )
    })?;
    let meta = std::fs::metadata(&path).ok()?;
    let mtime = meta.modified().ok()?;
    let len = meta.len();

    let lock = ATLAS_HYDRO_QUERY_CACHE.get_or_init(|| std::sync::RwLock::new(None));
    let needs_load = lock
        .read()
        .ok()
        .and_then(|g| {
            g.as_ref()
                .map(|c| c.path != path || c.mtime != mtime || c.len != len)
        })
        .unwrap_or(true);
    if needs_load {
        let built = build_atlas_hydro_index(path, mtime, len)?;
        if let Ok(mut wg) = lock.write() {
            *wg = Some(built);
        }
    }
    let guard = lock.read().ok()?;
    let cached = guard.as_ref()?;
    Some(query_atlas_index(cached, lat, lon))
}

/// Parses a single HTTP `Range: bytes=...` header against total file length `len`.
fn parse_single_byte_range(header_val: &str, len: u64) -> Option<(u64, u64)> {
    let spec = header_val.trim().strip_prefix("bytes=")?;
    if spec.contains(',') || len == 0 {
        return None;
    }
    let (s_part, e_part) = spec.split_once('-')?;
    let s_trim = s_part.trim();
    let e_trim = e_part.trim();
    if s_trim.is_empty() {
        let suffix: u64 = e_trim.parse().ok()?;
        if suffix == 0 {
            return None;
        }
        let take = suffix.min(len);
        return Some((len - take, len - 1));
    }
    let start: u64 = s_trim.parse().ok()?;
    if start >= len {
        return None;
    }
    let end = if e_trim.is_empty() {
        len - 1
    } else {
        let parsed: u64 = e_trim.parse().ok()?;
        parsed.min(len - 1)
    };
    if start > end {
        return None;
    }
    Some((start, end))
}

async fn serve_atlas_hydro_pmtiles(
    method: axum::http::Method,
    State(state): State<ApiState>,
    headers: axum::http::HeaderMap,
) -> Response {
    serve_atlas_pmtiles_file(method, state, headers, "river-atlas/compiled/hydro.pmtiles").await
}

async fn serve_atlas_catchments_pmtiles(
    method: axum::http::Method,
    State(state): State<ApiState>,
    headers: axum::http::HeaderMap,
) -> Response {
    serve_atlas_pmtiles_file(
        method,
        state,
        headers,
        "river-atlas/compiled/catchments.pmtiles",
    )
    .await
}

async fn serve_atlas_named_pmtiles(
    method: axum::http::Method,
    Path(archive): Path<String>,
    State(state): State<ApiState>,
    headers: axum::http::HeaderMap,
) -> Response {
    let (release_rel, flat_rel) = match archive.as_str() {
        "hydro.pmtiles" => ("tiles/hydro.pmtiles", "river-atlas/compiled/hydro.pmtiles"),
        "catchments.pmtiles" => (
            "tiles/catchments.pmtiles",
            "river-atlas/compiled/catchments.pmtiles",
        ),
        "coastal-terminal-audit.pmtiles" => (
            "tiles/coastal-terminal-audit.pmtiles",
            "river-atlas/compiled/coastal-terminal-audit.pmtiles",
        ),
        "drainage-divides.pmtiles" => (
            "tiles/drainage-divides.pmtiles",
            "river-atlas/compiled/drainage-divides.pmtiles",
        ),
        "solver-forcing-audit.pmtiles" => (
            "tiles/solver-forcing-audit.pmtiles",
            "river-atlas/compiled/solver-forcing-audit.pmtiles",
        ),
        "crosswalk-diagnostics.pmtiles" => (
            "tiles/crosswalk-diagnostics.pmtiles",
            "river-atlas/compiled/crosswalk-diagnostics.pmtiles",
        ),
        "topology-repairs.pmtiles" => (
            "tiles/topology-repairs.pmtiles",
            "river-atlas/compiled/topology-repairs.pmtiles",
        ),
        "degenerate-geometry.pmtiles" => (
            "tiles/degenerate-geometry.pmtiles",
            "river-atlas/compiled/degenerate-geometry.pmtiles",
        ),
        "runoff-destination.pmtiles" => (
            "tiles/runoff-destination.pmtiles",
            "river-atlas/compiled/runoff-destination.pmtiles",
        ),
        "interface-flux.pmtiles" => (
            "tiles/interface-flux.pmtiles",
            "river-atlas/compiled/interface-flux.pmtiles",
        ),
        "hydrology-state.pmtiles" => (
            "tiles/hydrology-state.pmtiles",
            "river-atlas/compiled/hydrology-state.pmtiles",
        ),
        "forecast-error.pmtiles" => (
            "tiles/forecast-error.pmtiles",
            "river-atlas/compiled/forecast-error.pmtiles",
        ),
        "gauge-observability.pmtiles" => (
            "tiles/gauge-observability.pmtiles",
            "river-atlas/compiled/gauge-observability.pmtiles",
        ),
        "patch-conflicts.pmtiles" => (
            "tiles/patch-conflicts.pmtiles",
            "river-atlas/compiled/patch-conflicts.pmtiles",
        ),
        "routing-disagreement.pmtiles" => (
            "tiles/routing-disagreement.pmtiles",
            "river-atlas/compiled/routing-disagreement.pmtiles",
        ),
        "terrain-routing-uncertainty.pmtiles" => (
            "tiles/terrain-routing-uncertainty.pmtiles",
            "river-atlas/compiled/terrain-routing-uncertainty.pmtiles",
        ),
        "routing-direction-uncertainty.pmtiles" => (
            "tiles/routing-direction-uncertainty.pmtiles",
            "river-atlas/compiled/routing-direction-uncertainty.pmtiles",
        ),
        "routing-destination-uncertainty.pmtiles" => (
            "tiles/routing-destination-uncertainty.pmtiles",
            "river-atlas/compiled/routing-destination-uncertainty.pmtiles",
        ),
        "gauge-upstream-coverage.pmtiles" => (
            "tiles/gauge-upstream-coverage.pmtiles",
            "river-atlas/compiled/gauge-upstream-coverage.pmtiles",
        ),
        "hydraulic-instability.pmtiles" => (
            "tiles/hydraulic-instability.pmtiles",
            "river-atlas/compiled/hydraulic-instability.pmtiles",
        ),
        "assimilation-innovation.pmtiles" => (
            "tiles/assimilation-innovation.pmtiles",
            "river-atlas/compiled/assimilation-innovation.pmtiles",
        ),
        "assimilation-storage.pmtiles" => (
            "tiles/assimilation-storage.pmtiles",
            "river-atlas/compiled/assimilation-storage.pmtiles",
        ),
        "forecast-skill.pmtiles" => (
            "tiles/forecast-skill.pmtiles",
            "river-atlas/compiled/forecast-skill.pmtiles",
        ),
        _ => return StatusCode::NOT_FOUND.into_response(),
    };
    let Some(dir) = state.context_dir.as_deref() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let Some(path) = resolve_release_or_flat(dir, release_rel, flat_rel) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    serve_atlas_pmtiles_path(method, headers, path, flat_rel).await
}

async fn get_engineering_dashboard(State(state): State<ApiState>) -> Response {
    let Some(dir) = state.context_dir.clone() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let bytes = tokio::task::spawn_blocking(move || -> Option<Vec<u8>> {
        let path = resolve_release_or_flat(
            &dir,
            "engineering_dashboard.json",
            "river-atlas/engineering_dashboard.json",
        )?;
        std::fs::read(&path).ok()
    })
    .await
    .ok()
    .flatten();
    let Some(body) = bytes else {
        return StatusCode::NOT_FOUND.into_response();
    };
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::CACHE_CONTROL, "no-cache")
        .body(Body::from(body))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

fn validate_pmtiles_v3_header(path: &std::path::Path) -> bool {
    use std::io::Read;
    let Ok(mut f) = std::fs::File::open(path) else {
        return false;
    };
    let mut hdr = [0u8; 8];
    if f.read_exact(&mut hdr).is_err() {
        return false;
    }
    &hdr[..7] == b"PMTiles" && hdr[7] == 3
}

async fn serve_atlas_pmtiles_file(
    method: axum::http::Method,
    state: ApiState,
    headers: axum::http::HeaderMap,
    rel_path: &str,
) -> Response {
    let Some(dir) = state.context_dir.as_deref() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let Some(path) = resolve_data_file(dir, rel_path) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    serve_atlas_pmtiles_path(method, headers, path, rel_path).await
}

async fn serve_atlas_pmtiles_path(
    method: axum::http::Method,
    headers: axum::http::HeaderMap,
    path: PathBuf,
    rel_path: &str,
) -> Response {
    let Ok(meta) = std::fs::metadata(&path) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if !validate_pmtiles_v3_header(&path) {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(serde_json::json!({
                "error": "invalid or corrupt PMTiles v3 archive",
                "archive": rel_path,
            })),
        )
            .into_response();
    }
    let len = meta.len();
    let (mtime_s, mtime_ns) = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| (d.as_secs(), d.subsec_nanos()))
        .unwrap_or((0, 0));
    let etag = format!("W/\"{len}-{mtime_s:x}-{mtime_ns:x}\"");

    if let Some(inm) = headers
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        && etag_matches_if_none_match(inm, &etag)
    {
        return Response::builder()
            .status(StatusCode::NOT_MODIFIED)
            .header(header::ETAG, &etag)
            .header(header::ACCEPT_RANGES, "bytes")
            .body(Body::empty())
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
    }

    if let Some(range_hdr) = headers.get(header::RANGE).and_then(|v| v.to_str().ok()) {
        let Some((start, end)) = parse_single_byte_range(range_hdr, len) else {
            return Response::builder()
                .status(StatusCode::RANGE_NOT_SATISFIABLE)
                .header(header::ACCEPT_RANGES, "bytes")
                .header(header::CONTENT_RANGE, format!("bytes */{len}"))
                .body(Body::empty())
                .unwrap_or_else(|_| StatusCode::RANGE_NOT_SATISFIABLE.into_response());
        };
        let chunk_len = (end - start + 1) as usize;
        if method == axum::http::Method::HEAD {
            return Response::builder()
                .status(StatusCode::PARTIAL_CONTENT)
                .header(header::CONTENT_TYPE, "application/octet-stream")
                .header(header::ACCEPT_RANGES, "bytes")
                .header(header::ETAG, &etag)
                .header(header::CACHE_CONTROL, "public, max-age=300")
                .header(header::CONTENT_RANGE, format!("bytes {start}-{end}/{len}"))
                .header(header::CONTENT_LENGTH, chunk_len.to_string())
                .body(Body::empty())
                .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
        }
        let read_path = path.clone();
        let bytes = tokio::task::spawn_blocking(move || -> std::io::Result<Vec<u8>> {
            use std::io::{Read, Seek, SeekFrom};
            let mut f = std::fs::File::open(read_path)?;
            f.seek(SeekFrom::Start(start))?;
            let mut buf = vec![0_u8; chunk_len];
            f.read_exact(&mut buf)?;
            Ok(buf)
        })
        .await;
        return match bytes {
            Ok(Ok(buf)) => Response::builder()
                .status(StatusCode::PARTIAL_CONTENT)
                .header(header::CONTENT_TYPE, "application/octet-stream")
                .header(header::ACCEPT_RANGES, "bytes")
                .header(header::ETAG, &etag)
                .header(header::CACHE_CONTROL, "public, max-age=300")
                .header(header::CONTENT_RANGE, format!("bytes {start}-{end}/{len}"))
                .header(header::CONTENT_LENGTH, buf.len().to_string())
                .body(Body::from(buf))
                .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response()),
            _ => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
        };
    }

    if method == axum::http::Method::HEAD {
        return Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "application/octet-stream")
            .header(header::ACCEPT_RANGES, "bytes")
            .header(header::ETAG, &etag)
            .header(header::CACHE_CONTROL, "public, max-age=300")
            .header(header::CONTENT_LENGTH, len.to_string())
            .body(Body::empty())
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
    }

    match tokio::fs::read(&path).await {
        Ok(buf) => Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "application/octet-stream")
            .header(header::ACCEPT_RANGES, "bytes")
            .header(header::ETAG, &etag)
            .header(header::CACHE_CONTROL, "public, max-age=300")
            .header(header::CONTENT_LENGTH, buf.len().to_string())
            .body(Body::from(buf))
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response()),
        Err(_) => StatusCode::NOT_FOUND.into_response(),
    }
}

async fn get_atlas_drainage(
    State(state): State<ApiState>,
    Query(q): Query<AtlasQueryParams>,
) -> Response {
    if !q.lat.is_finite() || !q.lon.is_finite() || q.lat.abs() > 90.0 || q.lon.abs() > 180.0 {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": "invalid lat/lon query parameters" })),
        )
            .into_response();
    }
    let Some(dir) = state.context_dir.clone() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let Some(index_path) = resolve_release_or_flat(
        &dir,
        "terrain/terrain-ownership-index.json",
        "river-atlas/compiled/terrain-ownership-index.json",
    ) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let (lat, lon) = (q.lat, q.lon);
    let in_corridor = tokio::task::spawn_blocking({
        let d = dir.clone();
        move || {
            query_atlas_hydro_at(&d, lat, lon)
                .and_then(|v| v.get("in_corridor").and_then(|b| b.as_bool()))
                .unwrap_or(false)
        }
    })
    .await
    .unwrap_or(false);

    let lookup_res = tokio::task::spawn_blocking(move || -> Option<serde_json::Value> {
        let raw = std::fs::read(&index_path).ok()?;
        let root: serde_json::Value = serde_json::from_slice(&raw).ok()?;
        let release_id = root.get("release_id").cloned().unwrap_or(serde_json::Value::Null);
        let base_dir = index_path.parent()?;
        let lookup_domain = |dom: &serde_json::Value, is_fine_patch: bool| -> Option<serde_json::Value> {
            let bounds = dom.get("bounds_wgs84")?.as_array()?;
            if bounds.len() != 4 {
                return None;
            }
            let (bw, bs, be, bn) = (
                bounds[0].as_f64()?,
                bounds[1].as_f64()?,
                bounds[2].as_f64()?,
                bounds[3].as_f64()?,
            );
            if lon < bw || lon > be || lat < bs || lat > bn {
                return None;
            }
            let cols = dom.get("cols")?.as_u64()? as usize;
            let rows = dom.get("rows")?.as_u64()? as usize;
            if cols == 0 || rows == 0 {
                return None;
            }
            let col = (((lon - bw) / (be - bw)) * cols as f64)
                .floor()
                .clamp(0.0, (cols - 1) as f64) as usize;
            let row_order = dom
                .get("row_order")
                .and_then(|v| v.as_str())
                .unwrap_or("north_to_south");
            let row = if row_order == "north_to_south" {
                (((bn - lat) / (bn - bs)) * rows as f64)
                    .floor()
                    .clamp(0.0, (rows - 1) as f64) as usize
            } else {
                (((lat - bs) / (bn - bs)) * rows as f64)
                    .floor()
                    .clamp(0.0, (rows - 1) as f64) as usize
            };
            let idx = row * cols + col;
            let nodata = dom
                .get("nodata_value")
                .and_then(|v| v.as_i64())
                .unwrap_or(-1);
            let code: i64 = if let Some(inline) = dom.get("codes").and_then(|v| v.as_array()) {
                inline.get(idx).and_then(|v| v.as_i64()).unwrap_or(nodata)
            } else if let Some(gpath_rel) = dom.get("grid_path").and_then(|v| v.as_str()) {
                let gpath = base_dir.join(gpath_rel);
                let enc = dom
                    .get("grid_encoding")
                    .and_then(|v| v.as_str())
                    .unwrap_or("u16_le");
                use std::io::{Read, Seek, SeekFrom};
                let mut f = std::fs::File::open(gpath).ok()?;
                if enc == "i32_le" {
                    f.seek(SeekFrom::Start((idx * 4) as u64)).ok()?;
                    let mut buf = [0u8; 4];
                    f.read_exact(&mut buf).ok()?;
                    i64::from(i32::from_le_bytes(buf))
                } else {
                    f.seek(SeekFrom::Start((idx * 2) as u64)).ok()?;
                    let mut buf = [0u8; 2];
                    f.read_exact(&mut buf).ok()?;
                    i64::from(u16::from_le_bytes(buf))
                }
            } else {
                nodata
            };
            if code == nodata {
                if is_fine_patch {
                    return None;
                }
                return Some(serde_json::json!({
                    "status": "unknown",
                    "found": false,
                    "resolution_sufficient": false,
                    "in_river_corridor": in_corridor,
                    "drainage_basin": null,
                    "receiving_reach": null,
                    "ownership_method": dom.get("ownership_method"),
                    "terrain_resolution_m": dom.get("terrain_resolution_m"),
                    "release_id": release_id,
                }));
            }
            if let Some(lookup) = dom.get("reach_lookup").and_then(|v| v.as_array())
                && let Some(rec) = lookup
                    .iter()
                    .find(|item| item.get("code").and_then(|v| v.as_i64()) == Some(code))
            {
                let method = dom
                    .get("ownership_method")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let method_uncertain = method.contains("voronoi")
                    || method.contains("coarse")
                    || method.contains("fallback")
                    || method.contains("unknown");
                let res_sufficient = dom
                    .get("resolution_sufficient")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(!method_uncertain)
                    && rec
                        .get("resolution_sufficient")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(true);
                if !res_sufficient {
                    if is_fine_patch {
                        return None;
                    }
                    return Some(serde_json::json!({
                        "status": "unknown",
                        "found": false,
                        "resolution_sufficient": false,
                        "in_river_corridor": in_corridor,
                        "drainage_basin": null,
                        "receiving_reach": null,
                        "ownership_method": dom.get("ownership_method"),
                        "terrain_resolution_m": dom.get("terrain_resolution_m"),
                        "provenance": rec.get("provenance"),
                        "confidence_uncalibrated": rec.get("confidence_uncalibrated"),
                        "release_id": release_id,
                    }));
                }
                return Some(serde_json::json!({
                    "status": "ok",
                    "found": true,
                    "resolution_sufficient": true,
                    "in_river_corridor": in_corridor,
                    "drainage_basin": rec.get("drainage_basin"),
                    "receiving_reach": rec.get("receiving_reach"),
                    "ownership_method": dom.get("ownership_method"),
                    "terrain_resolution_m": dom.get("terrain_resolution_m"),
                    "provenance": rec.get("provenance"),
                    "confidence_uncalibrated": rec.get("confidence_uncalibrated"),
                    "downstream_destination": rec.get("downstream_destination"),
                    "runoff_destination_kind": rec.get("runoff_destination_kind"),
                    "release_id": release_id,
                }));
            }
            None
        };

        // 1. Check ALL matching high-resolution adaptive divide patches deterministically
        //    (100% invariant to `fine_patches` array order).
        if let Some(patches) = root.get("fine_patches").and_then(|v| v.as_array()) {
            let mut candidates: Vec<(f64, f64, String, serde_json::Value)> = Vec::new();
            for patch in patches {
                if let Some(hit) = lookup_domain(patch, true) {
                    let res_m = patch
                        .get("terrain_resolution_m")
                        .and_then(|v| v.as_f64())
                        .unwrap_or(f64::MAX);
                    let dist_sq = patch
                        .get("bounds_wgs84")
                        .and_then(|v| v.as_array())
                        .filter(|b| b.len() == 4)
                        .and_then(|b| {
                            let cx = 0.5 * (b[0].as_f64()? + b[2].as_f64()?);
                            let cy = 0.5 * (b[1].as_f64()? + b[3].as_f64()?);
                            Some((lon - cx).powi(2) + (lat - cy).powi(2))
                        })
                        .unwrap_or(f64::MAX);
                    let dom_id = patch
                        .get("domain_id")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_owned();
                    candidates.push((res_m, dist_sq, dom_id, hit));
                }
            }
            if !candidates.is_empty() {
                candidates.sort_by(|a, b| {
                    a.0.total_cmp(&b.0)
                        .then_with(|| a.1.total_cmp(&b.1))
                        .then_with(|| a.2.cmp(&b.2))
                });
                let first_basin = candidates[0].3.get("drainage_basin").cloned();
                let first_reach = candidates[0].3.get("receiving_reach").cloned();
                let patch_conflict = candidates.iter().skip(1).any(|c| {
                    c.3.get("drainage_basin") != first_basin.as_ref()
                        || c.3.get("receiving_reach") != first_reach.as_ref()
                });
                let mut best = candidates.swap_remove(0).3;
                if let Some(obj) = best.as_object_mut() {
                    obj.insert("patch_conflict".to_owned(), serde_json::json!(patch_conflict));
                }
                return Some(best);
            }
        }
        // 2. Fall back to regional base domains.
        if let Some(domains) = root.get("domains").and_then(|v| v.as_array()) {
            for dom in domains {
                if let Some(hit) = lookup_domain(dom, false) {
                    return Some(hit);
                }
            }
        }
        Some(serde_json::json!({
            "status": "unknown",
            "found": false,
            "resolution_sufficient": false,
            "in_river_corridor": in_corridor,
            "drainage_basin": null,
            "receiving_reach": null,
            "release_id": release_id,
        }))
    })
    .await
    .ok()
    .flatten();

    match lookup_res {
        Some(payload) => (StatusCode::OK, Json(payload)).into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

async fn get_atlas_query(
    State(state): State<ApiState>,
    Query(q): Query<AtlasQueryParams>,
) -> Response {
    if !q.lat.is_finite() || !q.lon.is_finite() || q.lat.abs() > 90.0 || q.lon.abs() > 180.0 {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": "invalid lat/lon query parameters" })),
        )
            .into_response();
    }
    let Some(dir) = state.context_dir.clone() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let (lat, lon) = (q.lat, q.lon);
    let bfg_loaded = state.basin_flow_cache.load(&dir);
    let result = tokio::task::spawn_blocking(move || query_atlas_hydro_at(&dir, lat, lon))
        .await
        .ok()
        .flatten();

    match result {
        Some(mut payload) => {
            if let (Some(bfg), Some(obj)) = (bfg_loaded.as_ref(), payload.as_object_mut())
                && obj.get("found").and_then(|v| v.as_bool()).unwrap_or(false)
            {
                let graph = bfg.data.graph();
                let rid_str = obj.get("reach_id").and_then(|v| match v {
                    serde_json::Value::String(s) if !s.trim().is_empty() => {
                        Some(s.trim().to_owned())
                    }
                    serde_json::Value::Number(n) => Some(n.to_string()),
                    _ => None,
                });
                let ch_m = obj.get("chainage_m").and_then(|v| v.as_f64());
                let (seg_idx, seg_status) = match rid_str.as_deref() {
                    Some(rid) => {
                        let key = format!("atlas:{rid}");
                        let segs = bfg.data.reach_indices_by_atlas_parent(&key);
                        if segs.len() > 1 {
                            if let Some(ch) = ch_m
                                && let Some(i) = bfg.data.reach_index_by_atlas_chainage(&key, ch)
                            {
                                (Some(i), "resolved_chainage")
                            } else {
                                // Never silently fall back to segs[0] on multi-segment parents.
                                (None, "unresolved_chainage")
                            }
                        } else if segs.len() == 1 {
                            (Some(segs[0]), "resolved_single")
                        } else if let Some(i) = bfg.data.reach_index_by_id(&key) {
                            (Some(i), "resolved_single")
                        } else {
                            (None, "unmapped")
                        }
                    }
                    None => (None, "unmapped"),
                };
                obj.insert(
                    "atlas_reach_id".to_owned(),
                    obj.get("reach_id").cloned().unwrap_or(serde_json::Value::Null),
                );
                obj.insert(
                    "segment_resolution_status".to_owned(),
                    serde_json::json!(seg_status),
                );
                if seg_idx.is_none() {
                    obj.insert("segment_id".to_owned(), serde_json::Value::Null);
                }
                if let Some(ridx) = seg_idx {
                    let r = &graph.reaches[ridx];
                    let upstream_ids: Vec<&str> = bfg.data.upstream_reach_ids(ridx);
                    let area_unk = r.catchment_area_source.as_deref() == Some("unknown");
                    obj.insert("atlas_reach_id".to_owned(), obj.get("reach_id").cloned().unwrap_or(serde_json::Value::Null));
                    obj.insert("segment_id".to_owned(), serde_json::json!(r.reach_id));
                    obj.insert(
                        "local_area_km2".to_owned(),
                        serde_json::json!(if area_unk { None } else { Some((r.local_area_km2 * 10.0).round() / 10.0) }),
                    );
                    obj.insert(
                        "upstream_area_km2".to_owned(),
                        serde_json::json!(if area_unk { None } else { Some((r.upstream_area_km2 * 10.0).round() / 10.0) }),
                    );
                    obj.insert(
                        "area_source".to_owned(),
                        serde_json::json!(r.catchment_area_source),
                    );
                    obj.insert(
                        "ownership_status".to_owned(),
                        serde_json::json!(r.ownership_status),
                    );
                    obj.insert(
                        "ownership_method".to_owned(),
                        serde_json::json!(r.ownership_method),
                    );
                    obj.insert(
                        "graph_revision".to_owned(),
                        serde_json::json!(graph.graph_revision),
                    );
                    obj.insert(
                        "terrain_revision".to_owned(),
                        serde_json::json!(graph.terrain_revision),
                    );
                    obj.insert(
                        "upstream_segment_ids".to_owned(),
                        serde_json::json!(upstream_ids),
                    );
                }
            }
            (StatusCode::OK, Json(payload)).into_response()
        }
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

async fn get_live_alerts(
    State(state): State<ApiState>,
    headers: axum::http::HeaderMap,
) -> Response {
    let Some(dir) = state.context_dir.clone() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let found = tokio::task::spawn_blocking(move || {
        let mut path = dir.join("alerts-live.json");
        if !path.is_file() {
            if let Some(parent) = dir.parent() {
                path = parent.join("data").join("alerts-live.json");
            }
        }
        if !path.is_file() {
            return None;
        }
        let meta = std::fs::metadata(&path).ok()?;
        let mtime = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| (d.as_secs(), d.subsec_nanos()))
            .unwrap_or((0, 0));
        let etag = format!("W/\"{:x}-{:x}-{:x}\"", meta.len(), mtime.0, mtime.1);
        let bytes = std::fs::read(&path).ok()?;
        Some((etag, bytes))
    })
    .await
    .ok()
    .flatten();

    let Some((etag, body)) = found else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if let Some(inm) = headers
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
    {
        if inm == etag {
            return Response::builder()
                .status(StatusCode::NOT_MODIFIED)
                .header(header::ETAG, etag)
                .header(header::CACHE_CONTROL, "public, max-age=60")
                .body(Body::empty())
                .unwrap_or_else(|_| StatusCode::NOT_MODIFIED.into_response());
        }
    }
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::ETAG, etag)
        .header(header::CACHE_CONTROL, "public, max-age=60")
        .body(Body::from(body))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

async fn get_live_waterlevels(State(state): State<ApiState>) -> Response {
    if env_flag_enabled("ARUS_HIDE_LIVE_RV1") {
        return Json(serde_json::json!({ "stations": [] })).into_response();
    }
    let Some(dir) = state.context_dir.clone() else {
        return Json(serde_json::json!({ "stations": [] })).into_response();
    };
    let bytes = tokio::task::spawn_blocking(move || {
        let direct = dir.join("waterlevels-live.json");
        if direct.is_file() {
            return std::fs::read(&direct).ok();
        }
        if let Some(parent) = dir.parent() {
            let sibling = parent.join("data").join("waterlevels-live.json");
            if sibling.is_file() {
                return std::fs::read(&sibling).ok();
            }
        }
        None
    })
    .await
    .ok()
    .flatten();
    let body = bytes.unwrap_or_else(|| br#"{"stations":[]}"#.to_vec());
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::CACHE_CONTROL, "public, max-age=120")
        .body(Body::from(body))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

#[derive(Deserialize)]
struct CrossSectionQuery {
    lat: f64,
    lon: f64,
    river: Option<String>,
    max_dist_m: Option<f64>,
}

async fn get_live_river_stage_forecast(State(state): State<ApiState>) -> Response {
    if env_flag_enabled("ARUS_HIDE_LIVE_RV1") {
        return Json(serde_json::json!({ "stations": {} })).into_response();
    }
    let Some(dir) = state.context_dir.clone() else {
        return Json(serde_json::json!({ "stations": {} })).into_response();
    };
    let body = tokio::task::spawn_blocking(move || {
        let p = resolve_data_file(&dir, "river-stage-forecast.json")?;
        std::fs::read_to_string(p).ok()
    })
    .await
    .ok()
    .flatten()
    .unwrap_or_else(|| r#"{"stations":{}}"#.to_string());
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::CACHE_CONTROL, "public, max-age=300")
        .body(Body::from(body))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

struct CachedSpatialIndex {
    mtime: std::time::SystemTime,
    items: Vec<serde_json::Value>,
    grid: std::collections::HashMap<(i32, i32), Vec<usize>>,
}

static XS_INDEX_CACHE: std::sync::OnceLock<std::sync::RwLock<Option<CachedSpatialIndex>>> =
    std::sync::OnceLock::new();
static WB_INDEX_CACHE: std::sync::OnceLock<std::sync::RwLock<Option<CachedSpatialIndex>>> =
    std::sync::OnceLock::new();
static CH_INDEX_CACHE: std::sync::OnceLock<std::sync::RwLock<Option<CachedSpatialIndex>>> =
    std::sync::OnceLock::new();

fn load_cached_point_index(
    cache: &'static std::sync::OnceLock<std::sync::RwLock<Option<CachedSpatialIndex>>>,
    path: &std::path::Path,
    array_key: &str,
) -> Option<()> {
    let mtime = std::fs::metadata(path).ok()?.modified().ok()?;
    let lock = cache.get_or_init(|| std::sync::RwLock::new(None));
    if let Ok(guard) = lock.read()
        && let Some(c) = guard.as_ref()
        && c.mtime == mtime
    {
        return Some(());
    }
    let bytes = std::fs::read(path).ok()?;
    let root: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    let arr = root.get(array_key)?.as_array()?.clone();
    let mut grid: std::collections::HashMap<(i32, i32), Vec<usize>> = std::collections::HashMap::new();
    for (idx, item) in arr.iter().enumerate() {
        if let Some(b) = item.get("bbox").and_then(|v| v.as_array()).filter(|b| b.len() == 4) {
            let w = b[0].as_f64().unwrap_or(0.0);
            let s = b[1].as_f64().unwrap_or(0.0);
            let e = b[2].as_f64().unwrap_or(0.0);
            let n = b[3].as_f64().unwrap_or(0.0);
            for gx in (w * 10.0).floor() as i32..=(e * 10.0).floor() as i32 {
                for gy in (s * 10.0).floor() as i32..=(n * 10.0).floor() as i32 {
                    grid.entry((gx, gy)).or_default().push(idx);
                }
            }
        } else if let (Some(la), Some(lo)) = (
            item.get("lat").and_then(|v| v.as_f64()),
            item.get("lon").and_then(|v| v.as_f64()),
        ) {
            grid.entry(((lo * 10.0).floor() as i32, (la * 10.0).floor() as i32))
                .or_default()
                .push(idx);
        }
    }
    if let Ok(mut wguard) = lock.write() {
        *wguard = Some(CachedSpatialIndex { mtime, items: arr, grid });
    }
    Some(())
}

async fn get_live_cross_section(
    State(state): State<ApiState>,
    Query(q): Query<CrossSectionQuery>,
) -> Response {
    if env_flag_enabled("ARUS_HIDE_LIVE_RV1") {
        return Json(serde_json::json!({ "found": false })).into_response();
    }
    let Some(dir) = state.context_dir.clone() else {
        return Json(serde_json::json!({ "found": false })).into_response();
    };
    let lat = q.lat;
    let lon = q.lon;
    let max_dist_m = q.max_dist_m.unwrap_or(350.0).clamp(50.0, 2000.0);
    let river_hint: Option<String> = q.river.as_deref().and_then(|s| {
        let low = s.to_lowercase();
        let trimmed = low
            .trim()
            .trim_start_matches("sungai ")
            .trim_start_matches("sg. ")
            .trim_start_matches("sg ")
            .trim_start_matches("river ")
            .trim();
        let core = trimmed.split(" di ").next().unwrap_or(trimmed).trim();
        if core.len() >= 3 && !matches!(core, "river" | "sungai" | "canal" | "drain" | "stream" | "waterway") {
            Some(core.to_string())
        } else {
            None
        }
    });

    let found = tokio::task::spawn_blocking(move || -> Option<serde_json::Value> {
        let path = resolve_data_file(&dir, "t1-xs-index.json")?;
        load_cached_point_index(&XS_INDEX_CACHE, &path, "transects")?;
        let guard = XS_INDEX_CACHE.get()?.read().ok()?;
        let cached = guard.as_ref()?;
        let gx0 = (lon * 10.0).floor() as i32;
        let gy0 = (lat * 10.0).floor() as i32;
        let cos_l = lat.to_radians().cos().max(0.2);
        let mut best: Option<(f64, f64, &serde_json::Value)> = None;
        for dx in -1..=1 {
            for dy in -1..=1 {
                let Some(idxs) = cached.grid.get(&(gx0 + dx, gy0 + dy)) else {
                    continue;
                };
                for &idx in idxs {
                    let t = &cached.items[idx];
                    let Some(tlat) = t.get("lat").and_then(|v| v.as_f64()) else { continue; };
                    let Some(tlon) = t.get("lon").and_then(|v| v.as_f64()) else { continue; };
                    let d_m = ((tlat - lat) * 111_320.0).hypot((tlon - lon) * 111_320.0 * cos_l);
                    if d_m > max_dist_m {
                        continue;
                    }
                    let top_w = t.get("top_width_m").and_then(|v| v.as_f64()).unwrap_or(0.0);
                    let w_bonus = if d_m <= 60.0 { (top_w * 0.25).min(25.0) } else { 0.0 };
                    let name_bonus = if d_m <= 350.0 {
                        if let Some(ref hint) = river_hint {
                            let rn = t.get("river_name").and_then(|v| v.as_str()).unwrap_or("").to_lowercase();
                            if rn.contains(hint.as_str()) { 120.0 } else { 0.0 }
                        } else {
                            0.0
                        }
                    } else {
                        0.0
                    };
                    let score = d_m - w_bonus - name_bonus;
                    if best.map(|(bs, _, _)| score < bs).unwrap_or(true) {
                        best = Some((score, d_m, t));
                    }
                }
            }
        }
        best.map(|(_, d_m, t)| {
            let mut obj = t.clone();
            if let Some(m) = obj.as_object_mut() {
                if !m.contains_key("river")
                    && let Some(rn) = m.get("river_name").cloned()
                {
                    m.insert("river".to_string(), rn);
                }
                m.insert("found".to_string(), serde_json::json!(true));
                m.insert("snap_dist_m".to_string(), serde_json::json!(d_m.round()));
            }
            obj
        })
    })
    .await
    .ok()
    .flatten();

    let payload = found.unwrap_or_else(|| serde_json::json!({ "found": false }));
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::CACHE_CONTROL, "public, max-age=300")
        .body(Body::from(payload.to_string()))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

#[derive(Deserialize)]
struct WaterbodyQuery {
    lat: f64,
    lon: f64,
}

pub(crate) fn resolve_data_file(dir: &std::path::Path, fname: &str) -> Option<std::path::PathBuf> {
    let cand = dir.join(fname);
    if cand.is_file() {
        return Some(cand);
    }
    if let Some(parent) = dir.parent() {
        let sib = parent.join("data").join(fname);
        if sib.is_file() {
            return Some(sib);
        }
    }
    None
}

fn point_in_lonlat_ring(lon: f64, lat: f64, ring: &[serde_json::Value]) -> bool {
    let n = ring.len();
    if n < 3 {
        return false;
    }
    let mut inside = false;
    let mut j = n - 1;
    for i in 0..n {
        let xi = ring[i].get(0).and_then(|v| v.as_f64()).unwrap_or(0.0);
        let yi = ring[i].get(1).and_then(|v| v.as_f64()).unwrap_or(0.0);
        let xj = ring[j].get(0).and_then(|v| v.as_f64()).unwrap_or(0.0);
        let yj = ring[j].get(1).and_then(|v| v.as_f64()).unwrap_or(0.0);
        let intersect = ((yi > lat) != (yj > lat))
            && (lon < (xj - xi) * (lat - yi) / ((yj - yi) + 1e-12) + xi);
        if intersect {
            inside = !inside;
        }
        j = i;
    }
    inside
}

async fn get_live_waterbody(
    State(state): State<ApiState>,
    Query(q): Query<WaterbodyQuery>,
) -> Response {
    let Some(dir) = state.context_dir.clone() else {
        return Json(serde_json::json!({ "found": false })).into_response();
    };
    let lat = q.lat;
    let lon = q.lon;
    let found = tokio::task::spawn_blocking(move || -> Option<serde_json::Value> {
        let path = resolve_data_file(&dir, "waterbodies-index.json")?;
        load_cached_point_index(&WB_INDEX_CACHE, &path, "waterbodies")?;
        let guard = WB_INDEX_CACHE.get()?.read().ok()?;
        let cached = guard.as_ref()?;
        let gx0 = (lon * 10.0).floor() as i32;
        let gy0 = (lat * 10.0).floor() as i32;
        let pad = 0.00035; // ~35 m shoreline tolerance
        let mut seen = std::collections::HashSet::new();
        for dx in -1..=1 {
            for dy in -1..=1 {
                let Some(idxs) = cached.grid.get(&(gx0 + dx, gy0 + dy)) else { continue; };
                for &idx in idxs {
                    if !seen.insert(idx) { continue; }
                    let wb = &cached.items[idx];
                    let Some(b) = wb.get("bbox").and_then(|v| v.as_array()).filter(|b| b.len() == 4) else { continue; };
                    let (min_lon, min_lat, max_lon, max_lat) = (
                        b[0].as_f64().unwrap_or(0.0),
                        b[1].as_f64().unwrap_or(0.0),
                        b[2].as_f64().unwrap_or(0.0),
                        b[3].as_f64().unwrap_or(0.0),
                    );
                    if lon < min_lon - pad || lon > max_lon + pad || lat < min_lat - pad || lat > max_lat + pad {
                        continue;
                    }
                    let Some(ring) = wb.get("ring").and_then(|v| v.as_array()) else { continue; };
                    if point_in_lonlat_ring(lon, lat, ring) {
                        let mut obj = wb.clone();
                        if let Some(m) = obj.as_object_mut() {
                            m.remove("ring");
                            m.insert("found".to_string(), serde_json::json!(true));
                        }
                        return Some(obj);
                    }
                }
            }
        }
        None
    })
    .await
    .ok()
    .flatten();

    let payload = found.unwrap_or_else(|| serde_json::json!({ "found": false }));
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::CACHE_CONTROL, "public, max-age=300")
        .body(Body::from(payload.to_string()))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

#[derive(Deserialize)]
struct RiverChannelsQuery {
    bbox: Option<String>,
}

async fn get_live_river_channels(
    State(state): State<ApiState>,
    Query(q): Query<RiverChannelsQuery>,
) -> Response {
    let Some(dir) = state.context_dir.clone() else {
        return Json(serde_json::json!({ "type": "FeatureCollection", "features": [] })).into_response();
    };
    let bbox_filter: Option<[f64; 4]> = q.bbox.as_deref().and_then(|s| {
        let parts: Vec<f64> = s.split(',').filter_map(|p| p.trim().parse::<f64>().ok()).collect();
        if parts.len() == 4 {
            Some([parts[0], parts[1], parts[2], parts[3]])
        } else {
            None
        }
    });

    let body = tokio::task::spawn_blocking(move || -> Option<String> {
        let path = resolve_data_file(&dir, "river-channels.geojson")?;
        let mtime = std::fs::metadata(&path).ok()?.modified().ok()?;
        let lock = CH_INDEX_CACHE.get_or_init(|| std::sync::RwLock::new(None));
        let needs_load = lock
            .read()
            .ok()
            .and_then(|g| g.as_ref().map(|c| c.mtime != mtime))
            .unwrap_or(true);
        if needs_load {
            let bytes = std::fs::read(&path).ok()?;
            let root: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
            let feats = root.get("features")?.as_array()?.clone();
            let mut grid: std::collections::HashMap<(i32, i32), Vec<usize>> = std::collections::HashMap::new();
            for (idx, f) in feats.iter().enumerate() {
                if let Some(b) = f.get("properties").and_then(|p| p.get("bbox")).and_then(|v| v.as_array()).filter(|b| b.len() == 4) {
                    let (bw, bs, be, bn) = (
                        b[0].as_f64().unwrap_or(0.0),
                        b[1].as_f64().unwrap_or(0.0),
                        b[2].as_f64().unwrap_or(0.0),
                        b[3].as_f64().unwrap_or(0.0),
                    );
                    for gx in (bw * 10.0).floor() as i32..=(be * 10.0).floor() as i32 {
                        for gy in (bs * 10.0).floor() as i32..=(bn * 10.0).floor() as i32 {
                            grid.entry((gx, gy)).or_default().push(idx);
                        }
                    }
                }
            }
            if let Ok(mut wg) = lock.write() {
                *wg = Some(CachedSpatialIndex { mtime, items: feats, grid });
            }
        }
        let guard = lock.read().ok()?;
        let cached = guard.as_ref()?;
        let Some([w, s, e, n]) = bbox_filter else {
            return serde_json::to_string(&serde_json::json!({
                "type": "FeatureCollection",
                "count": cached.items.len(),
                "features": cached.items
            }))
            .ok();
        };
        let mut seen = std::collections::HashSet::new();
        let mut kept: Vec<&serde_json::Value> = Vec::new();
        let gx0 = (w * 10.0).floor() as i32;
        let gx1 = (e * 10.0).floor() as i32;
        let gy0 = (s * 10.0).floor() as i32;
        let gy1 = (n * 10.0).floor() as i32;
        for gx in gx0..=gx1 {
            for gy in gy0..=gy1 {
                let Some(idxs) = cached.grid.get(&(gx, gy)) else { continue; };
                for &idx in idxs {
                    if !seen.insert(idx) { continue; }
                    let f = &cached.items[idx];
                    if let Some(b) = f.get("properties").and_then(|p| p.get("bbox")).and_then(|v| v.as_array()).filter(|b| b.len() == 4) {
                        let bw = b[0].as_f64().unwrap_or(-180.0);
                        let bs = b[1].as_f64().unwrap_or(-90.0);
                        let be = b[2].as_f64().unwrap_or(180.0);
                        let bn = b[3].as_f64().unwrap_or(90.0);
                        if be >= w && bw <= e && bn >= s && bs <= n {
                            kept.push(f);
                        }
                    }
                }
            }
        }
        serde_json::to_string(&serde_json::json!({
            "type": "FeatureCollection",
            "count": kept.len(),
            "features": kept
        }))
        .ok()
    })
    .await
    .ok()
    .flatten()
    .unwrap_or_else(|| r#"{"type":"FeatureCollection","features":[]}"#.to_string());

    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::CACHE_CONTROL, "public, max-age=300")
        .body(Body::from(body))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

pub(crate) fn resolve_weather_global_dir(state: &ApiState) -> Option<std::path::PathBuf> {
    if let Ok(env_dir) = std::env::var("ARUS_WEATHER_GLOBAL_DIR")
        && !env_dir.trim().is_empty()
    {
        let p = std::path::PathBuf::from(env_dir.trim());
        if p.is_dir() {
            return Some(p);
        }
    }
    let dir = state.context_dir.as_ref()?;
    let direct = dir.join("weather-global");
    if direct.is_dir() {
        return Some(direct);
    }
    dir.parent()
        .map(|p| p.join("data").join("weather-global"))
        .filter(|p| p.is_dir())
}

async fn get_weather_global_meta(State(state): State<ApiState>) -> Response {
    let Some(wdir) = resolve_weather_global_dir(&state) else {
        return Response::builder()
            .status(StatusCode::NOT_FOUND)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(r#"{"error":"global weather dataset not configured"}"#))
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
    };
    let bytes = tokio::task::spawn_blocking(move || std::fs::read(wdir.join("meta.json")).ok())
        .await
        .ok()
        .flatten();
    match bytes {
        Some(b) => Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::CACHE_CONTROL, "public, max-age=300")
            .body(Body::from(b))
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response()),
        None => Response::builder()
            .status(StatusCode::NOT_FOUND)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(r#"{"error":"global weather metadata unavailable"}"#))
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response()),
    }
}

async fn get_weather_global_synoptic(
    State(state): State<ApiState>,
    req_headers: axum::http::HeaderMap,
) -> Response {
    let Some(wdir) = resolve_weather_global_dir(&state) else {
        return Response::builder()
            .status(StatusCode::NOT_FOUND)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(r#"{"error":"global weather dataset not configured"}"#))
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
    };
    let path = wdir.join("synoptic.json");
    let inm = req_headers
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let outcome = tokio::task::spawn_blocking(move || {
        let meta = std::fs::metadata(&path).ok()?;
        let mtime = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_secs());
        let etag = format!("\"synoptic-{}-{}\"", meta.len(), mtime);
        let matched = inm.as_deref().is_some_and(|hdr| {
            hdr.split(',').any(|tok| {
                let t = tok.trim();
                t == "*" || t == etag || t.strip_prefix("W/") == Some(etag.as_str())
            })
        });
        if matched {
            return Some((etag, None));
        }
        let bytes = std::fs::read(&path).ok()?;
        Some((etag, Some(bytes)))
    })
    .await
    .ok()
    .flatten();
    match outcome {
        Some((etag, None)) => Response::builder()
            .status(StatusCode::NOT_MODIFIED)
            .header(header::ETAG, etag)
            .header(header::CACHE_CONTROL, "public, max-age=300")
            .body(Body::empty())
            .unwrap_or_else(|_| StatusCode::NOT_MODIFIED.into_response()),
        Some((etag, Some(bytes))) => Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::ETAG, etag)
            .header(header::CACHE_CONTROL, "public, max-age=300")
            .body(Body::from(bytes))
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response()),
        None => Response::builder()
            .status(StatusCode::NOT_FOUND)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(r#"{"error":"synoptic diagnostics unavailable"}"#))
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response()),
    }
}

async fn get_weather_global_step(
    State(state): State<ApiState>,
    Path(step_raw): Path<String>,
) -> Response {
    let step_clean = step_raw.trim_end_matches(".png");
    let Ok(step_h) = step_clean.parse::<u32>() else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    if step_h > 240 {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let Some(wdir) = resolve_weather_global_dir(&state) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let fname = format!("step_{step_h:03}.png");
    let bytes = tokio::task::spawn_blocking(move || std::fs::read(wdir.join(fname)).ok())
        .await
        .ok()
        .flatten();
    match bytes {
        Some(b) => Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "image/png")
            .header(header::CACHE_CONTROL, "public, max-age=1800")
            .body(Body::from(b))
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response()),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

pub(crate) fn resolve_weather_regional_dir(state: &ApiState) -> Option<std::path::PathBuf> {
    if let Ok(env_dir) = std::env::var("ARUS_WEATHER_REGIONAL_DIR")
        && !env_dir.trim().is_empty()
    {
        let p = std::path::PathBuf::from(env_dir.trim());
        if p.is_dir() {
            return Some(p);
        }
    }
    if let Some(dir) = &state.context_dir {
        let cand = dir.join("radar-2km");
        if cand.is_dir() {
            return Some(cand);
        }
        if let Some(parent) = dir.parent() {
            let sib = parent.join("data").join("radar-2km");
            if sib.is_dir() {
                return Some(sib);
            }
        }
    }
    None
}

async fn get_weather_regional_meta(State(state): State<ApiState>) -> Response {
    let Some(rdir) = resolve_weather_regional_dir(&state) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let bytes = tokio::task::spawn_blocking(move || std::fs::read(rdir.join("meta.json")).ok())
        .await
        .ok()
        .flatten();
    match bytes {
        Some(b) => Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::CACHE_CONTROL, "public, max-age=120")
            .body(Body::from(b))
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response()),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

async fn get_weather_regional_step(
    State(state): State<ApiState>,
    Path(step_raw): Path<String>,
) -> Response {
    let step_clean = step_raw.trim_end_matches(".png");
    let Ok(step_min) = step_clean.parse::<i32>() else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    if !(-720..=360).contains(&step_min) {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let Some(rdir) = resolve_weather_regional_dir(&state) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let fname = format!("step_{step_min}.png");
    let bytes = tokio::task::spawn_blocking(move || std::fs::read(rdir.join(fname)).ok())
        .await
        .ok()
        .flatten();
    match bytes {
        Some(b) => Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "image/png")
            .header(header::CACHE_CONTROL, "public, max-age=300")
            .body(Body::from(b))
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response()),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

#[derive(Deserialize)]
struct WeatherGlobalMeta {
    run_utc: String,
    resolution_deg: f64,
    u_range_ms: [f32; 2],
    v_range_ms: [f32; 2],
    tp3h_max_mm: f32,
    steps_h: Vec<u32>,
    sources: Vec<String>,
}

fn sample_weather_rgba(
    rgba: &[u8],
    width: usize,
    height: usize,
    lat: f64,
    lon: f64,
    meta: &WeatherGlobalMeta,
) -> (f32, f32, f32) {
    let lon_w = ((lon + 180.0).rem_euclid(360.0)) / 360.0 * width as f64;
    let lat_n = ((90.0 - lat.clamp(-90.0, 90.0)) / 180.0) * (height - 1) as f64;
    let c0 = (lon_w.floor() as usize) % width;
    let c1 = (c0 + 1) % width;
    let r0 = (lat_n.floor() as usize).min(height - 1);
    let r1 = (r0 + 1).min(height - 1);
    let tx = (lon_w - lon_w.floor()) as f32;
    let ty = (lat_n - lat_n.floor()) as f32;
    let read = |r: usize, c: usize| -> (f32, f32, f32) {
        let i = (r * width + c) * 4;
        let u = meta.u_range_ms[0]
            + (f32::from(rgba[i]) / 255.0) * (meta.u_range_ms[1] - meta.u_range_ms[0]);
        let v = meta.v_range_ms[0]
            + (f32::from(rgba[i + 1]) / 255.0) * (meta.v_range_ms[1] - meta.v_range_ms[0]);
        let f = f32::from(rgba[i + 2]) / 255.0;
        let p = f * f * meta.tp3h_max_mm;
        (u, v, p)
    };
    let (u00, v00, p00) = read(r0, c0);
    let (u10, v10, p10) = read(r0, c1);
    let (u01, v01, p01) = read(r1, c0);
    let (u11, v11, p11) = read(r1, c1);
    let w00 = (1.0 - tx) * (1.0 - ty);
    let w10 = tx * (1.0 - ty);
    let w01 = (1.0 - tx) * ty;
    let w11 = tx * ty;
    (
        u00 * w00 + u10 * w10 + u01 * w01 + u11 * w11,
        v00 * w00 + v10 * w10 + v01 * w01 + v11 * w11,
        p00 * w00 + p10 * w10 + p01 * w01 + p11 * w11,
    )
}

#[derive(Deserialize)]
struct WeatherPointQuery {
    lat: f64,
    lon: f64,
}

async fn get_weather_point(
    State(state): State<ApiState>,
    headers: axum::http::HeaderMap,
    Query(q): Query<WeatherPointQuery>,
) -> Response {
    if let Ok(expected) = std::env::var("ARUS_WEATHER_API_KEY")
        && !expected.is_empty()
    {
        let provided = headers
            .get("x-api-key")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        if provided != expected {
            return Response::builder()
                .status(StatusCode::UNAUTHORIZED)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"error":"missing or invalid x-api-key"}"#))
                .unwrap_or_else(|_| StatusCode::UNAUTHORIZED.into_response());
        }
    }
    if !q.lat.is_finite() || !q.lon.is_finite() || q.lat.abs() > 90.0 || q.lon.abs() > 180.0 {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let Some(wdir) = resolve_weather_global_dir(&state) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let rdir = resolve_weather_regional_dir(&state);
    let lat = q.lat;
    let lon = q.lon;
    let weather_cache = Arc::clone(&state.weather_cache);
    let out = tokio::task::spawn_blocking(move || -> Result<serde_json::Value, String> {
        let meta_raw = std::fs::read_to_string(wdir.join("meta.json"))
            .map_err(|e| format!("read meta: {e}"))?;
        let meta: WeatherGlobalMeta =
            serde_json::from_str(&meta_raw).map_err(|e| format!("parse meta: {e}"))?;
        let mut series = Vec::with_capacity(meta.steps_h.len());
        for &step_h in &meta.steps_h {
            let p = wdir.join(format!("step_{step_h:03}.png"));
            let Some(frame) = decode_png_cached(&weather_cache, &p) else {
                continue;
            };
            if frame.channels < 4 {
                continue;
            }
            let (u, v, tp3h) = sample_weather_rgba(
                &frame.rgba,
                frame.width,
                frame.height,
                lat,
                lon,
                &meta,
            );
            let spd_kmh = (u.hypot(v) * 3.6 * 10.0).round() / 10.0;
            let dir_deg = ((-u).atan2(-v).to_degrees().rem_euclid(360.0)).round();
            series.push(serde_json::json!({
                "step_h": step_h,
                "u10_ms": (u * 100.0).round() / 100.0,
                "v10_ms": (v * 100.0).round() / 100.0,
                "wind_speed_kmh": spd_kmh,
                "wind_dir_deg": dir_deg,
                "rain_3h_mm": (tp3h * 100.0).round() / 100.0,
                "rain_mm_hr": ((tp3h / 3.0) * 100.0).round() / 100.0,
            }));
        }
        let mut regional_val = serde_json::Value::Null;
        if let Some(ref rd) = rdir
            && let Ok(rmeta_raw) = std::fs::read_to_string(rd.join("meta.json"))
            && let Ok(rmeta) = serde_json::from_str::<serde_json::Value>(&rmeta_raw)
            && let Some(bounds) = rmeta.get("bounds").and_then(|v| v.as_array())
            && bounds.len() == 4
        {
            let bw = bounds[0].as_f64().unwrap_or(0.0);
            let bs = bounds[1].as_f64().unwrap_or(0.0);
            let be = bounds[2].as_f64().unwrap_or(0.0);
            let bn = bounds[3].as_f64().unwrap_or(0.0);
            let max_mm = rmeta.get("max_mm_hr").and_then(|v| v.as_f64()).unwrap_or(60.0);
            if lon >= bw && lon <= be && lat >= bs && lat <= bn
                && let Some(steps_min) = rmeta.get("steps_min").and_then(|v| v.as_array())
            {
                let mut reg_steps = Vec::new();
                for sv in steps_min {
                    let Some(sm) = sv.as_i64() else { continue };
                    if sm % 60 != 0 && sm != 0 {
                        continue;
                    }
                    let p = rd.join(format!("step_{sm}.png"));
                    let Some(frame) = decode_png_cached(&weather_cache, &p) else {
                        continue;
                    };
                    let tw = frame.width;
                    let th = frame.height;
                    let ch = frame.channels;
                    let buf = &frame.rgba;
                    if tw < 2 || th < 2 || buf.len() < tw * th * ch {
                        continue;
                    }
                    let cf = (((lon - bw) / (be - bw)) * tw as f64 - 0.5).clamp(0.0, (tw - 1) as f64);
                    let rf = (((bn - lat) / (bn - bs)) * th as f64 - 0.5).clamp(0.0, (th - 1) as f64);
                    let c0 = cf.floor() as usize;
                    let c1 = (c0 + 1).min(tw - 1);
                    let r0 = rf.floor() as usize;
                    let r1 = (r0 + 1).min(th - 1);
                    let tx = cf - c0 as f64;
                    let ty = rf - r0 as f64;
                    let v00 = buf[(r0 * tw + c0) * ch] as f64;
                    let v10 = buf[(r0 * tw + c1) * ch] as f64;
                    let v01 = buf[(r1 * tw + c0) * ch] as f64;
                    let v11 = buf[(r1 * tw + c1) * ch] as f64;
                    let b = v00 * (1.0 - tx) * (1.0 - ty)
                        + v10 * tx * (1.0 - ty)
                        + v01 * (1.0 - tx) * ty
                        + v11 * tx * ty;
                    let f = b / 255.0;
                    let mm_hr = (f * f * max_mm * 100.0).round() / 100.0;
                    reg_steps.push(serde_json::json!({
                        "step_min": sm,
                        "rain_mm_hr": mm_hr,
                    }));
                }
                if !reg_steps.is_empty() {
                    regional_val = serde_json::json!({
                        "issued_utc": rmeta.get("issued_utc").and_then(|v| v.as_str()).unwrap_or(""),
                        "steps": reg_steps,
                    });
                }
            }
        }
        Ok(serde_json::json!({
            "run_utc": meta.run_utc,
            "lat": lat,
            "lon": lon,
            "resolution_deg": meta.resolution_deg,
            "sources": meta.sources,
            "steps": series,
            "regional": regional_val,
        }))
    })
    .await;
    match out {
        Ok(Ok(val)) => {
            let body = serde_json::to_string(&val).unwrap_or_else(|_| "{}".to_string());
            Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::CACHE_CONTROL, "public, max-age=300")
                .body(Body::from(body))
                .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
        }
        _ => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

async fn get_live_basin_grid(
    State(state): State<ApiState>,
    Path(basin): Path<String>,
) -> Result<Response, (StatusCode, Json<ErrorResponse>)> {
    crate::context::validate_basin_id(&basin).map_err(|e| map_sim_error((400, e)))?;
    if !live_f1_basin_allowed(&basin) {
        return Err(not_found(format!("live grid for basin {basin} is disabled")));
    }
    let Some(dir) = state.context_dir.clone() else {
        return Err(not_found("no live context directory configured".to_owned()));
    };
    let path = dir.join("live").join(&basin).join("grid.json");
    let bytes = tokio::fs::read(&path)
        .await
        .map_err(|_| not_found(format!("live grid for basin {basin} not cached")))?;
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::CACHE_CONTROL, "public, max-age=120")
        .body(Body::from(bytes))
        .map_err(internal_error)
}

async fn get_live_basin_frames_bin(
    State(state): State<ApiState>,
    Path(basin): Path<String>,
) -> Result<Response, (StatusCode, Json<ErrorResponse>)> {
    crate::context::validate_basin_id(&basin).map_err(|e| map_sim_error((400, e)))?;
    if !live_f1_basin_allowed(&basin) {
        return Err(not_found(format!("live frames for basin {basin} are disabled")));
    }
    let Some(dir) = state.context_dir.clone() else {
        return Err(not_found("no live context directory configured".to_owned()));
    };
    let path = dir.join("live").join(&basin).join("frames.bin");
    let bytes = tokio::fs::read(&path)
        .await
        .map_err(|_| not_found(format!("live frames for basin {basin} not cached")))?;
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/octet-stream")
        .header(header::CACHE_CONTROL, "public, max-age=120")
        .body(Body::from(bytes))
        .map_err(internal_error)
}

async fn get_context(
    State(state): State<ApiState>,
    Query(query): Query<ContextQuery>,
) -> Result<Response, (StatusCode, Json<ErrorResponse>)> {
    let Some(dir) = state.context_dir.clone() else {
        let body = serde_json::to_vec(&serde_json::json!({ "context": null }))
            .map_err(internal_error)?;
        return Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::CACHE_CONTROL, "public, max-age=60")
            .body(Body::from(body))
            .map_err(internal_error);
    };
    let body = match load_context_async(dir, query.basin).await {
        Ok(resp) => serde_json::to_vec(&resp).map_err(internal_error)?,
        Err((404, _)) => serde_json::to_vec(&serde_json::json!({ "context": null }))
            .map_err(internal_error)?,
        Err(err) => return Err(map_sim_error(err)),
    };
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::CACHE_CONTROL, "public, max-age=60")
        .body(Body::from(body))
        .map_err(internal_error)
}

fn has_internal_token(headers: &axum::http::HeaderMap) -> bool {
    std::env::var("ARUS_INTERNAL_TOKEN")
        .ok()
        .filter(|t| !t.is_empty())
        .is_some_and(|expected| {
            headers
                .get("x-arus-internal-token")
                .and_then(|v| v.to_str().ok())
                .is_some_and(|got| got == expected)
        })
}

async fn post_job(
    State(state): State<ApiState>,
    req: axum::extract::Request,
) -> Result<(StatusCode, Json<SimulationJobRecord>), (StatusCode, Json<ErrorResponse>)> {
    // Reject disabled async jobs BEFORE buffering up to 32 MiB of JSON body.
    if !state.config.features.allow_async_jobs && !has_internal_token(req.headers()) {
        return Err(forbidden(
            "async high-resolution jobs are disabled on this server",
        ));
    }
    let request: CreateSimulationRequest = read_json_body(req, MAX_JOB_BODY_BYTES).await?;
    if request.ascii_dem.is_some() && !state.config.features.allow_byod_dem_upload {
        return Err(forbidden(
            "BYOD ASCII DEM upload is disabled on this server",
        ));
    }
    let mut limits = sim::ExecutionLimits::async_job();
    limits.max_cells = state.config.limits.max_job_cells;
    limits.timeout_secs = state.config.limits.job_timeout_secs;
    let record = state
        .jobs
        .submit_with_limits(Arc::clone(&state.interactive), request, limits)
        .map_err(|(code, error)| {
            (
                StatusCode::from_u16(code).unwrap_or(StatusCode::BAD_REQUEST),
                Json(ErrorResponse { error }),
            )
        })?;
    Ok((StatusCode::ACCEPTED, Json(record)))
}

async fn list_jobs(
    State(state): State<ApiState>,
    headers: axum::http::HeaderMap,
) -> Result<Json<Vec<SimulationJobRecord>>, (StatusCode, Json<ErrorResponse>)> {
    if !state.config.features.allow_async_jobs && !has_internal_token(&headers) {
        return Err(forbidden(
            "async high-resolution jobs are disabled on this server",
        ));
    }
    Ok(Json(state.jobs.list()))
}

async fn get_job(
    State(state): State<ApiState>,
    headers: axum::http::HeaderMap,
    Path(job_id): Path<String>,
) -> Result<Json<SimulationJobRecord>, (StatusCode, Json<ErrorResponse>)> {
    if !state.config.features.allow_async_jobs && !has_internal_token(&headers) {
        return Err(forbidden(
            "async high-resolution jobs are disabled on this server",
        ));
    }
    state
        .jobs
        .get(&job_id)
        .map(Json)
        .ok_or_else(|| not_found(format!("job {job_id} not found")))
}

async fn cancel_job(
    State(state): State<ApiState>,
    headers: axum::http::HeaderMap,
    Path(job_id): Path<String>,
) -> Result<Json<SimulationJobRecord>, (StatusCode, Json<ErrorResponse>)> {
    if !state.config.features.allow_async_jobs && !has_internal_token(&headers) {
        return Err(forbidden(
            "async high-resolution jobs are disabled on this server",
        ));
    }
    state
        .jobs
        .cancel(&job_id)
        .map(Json)
        .ok_or_else(|| not_found(format!("job {job_id} not found")))
}

async fn post_execution_plan(
    State(state): State<ApiState>,
    Json(mut request): Json<ExecutionPlanRequest>,
) -> Result<Json<ExecutionPlanDecision>, (StatusCode, Json<ErrorResponse>)> {
    if !request.domain_width_m.is_finite()
        || request.domain_width_m <= 0.0
        || !request.domain_height_m.is_finite()
        || request.domain_height_m <= 0.0
    {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(ErrorResponse {
                error: "domain_width_m and domain_height_m must be positive finite numbers"
                    .to_owned(),
            }),
        ));
    }
    request
        .max_webgpu_cells
        .get_or_insert(state.config.max_sim_cells_webgpu);
    request
        .max_server_cells
        .get_or_insert(state.config.max_sim_cells_server);
    request
        .allow_prescribed_bed_events
        .get_or_insert(state.config.allow_prescribed_bed_events);
    request.has_cuda.get_or_insert_with(|| {
        state
            .config
            .compute_backend
            .to_ascii_lowercase()
            .contains("cuda")
    });
    Ok(Json(ExecutionPlanner::plan(&request)))
}

async fn post_basin_job(
    State(state): State<ApiState>,
    req: axum::extract::Request,
) -> Result<(StatusCode, Json<BasinJobRecord>), (StatusCode, Json<ErrorResponse>)> {
    // Reject disabled async basin jobs BEFORE buffering up to 32 MiB of JSON body.
    if !state.config.features.allow_async_jobs && !has_internal_token(req.headers()) {
        return Err(forbidden(
            "async 1D basin jobs are disabled on this server",
        ));
    }
    let request: BasinJobRequest = read_json_body(req, MAX_JOB_BODY_BYTES).await?;

    if !request.interventions.is_empty()
        || !request.bunds.is_empty()
        || !request.ponds.is_empty()
        || !request.surface_interventions.is_empty()
    {
        return Err(unprocessable(
            "2D surface interventions are not physically valid on 1D catchment routing".to_owned(),
        ));
    }

    if let Some(scale) = request.storm_scale
        && (!scale.is_finite() || !(0.1..=5.0).contains(&scale))
    {
        return Err(unprocessable(format!(
            "storm_scale {scale} must be finite and within 0.1..=5.0"
        )));
    }

    let max_steps = if state.config.mode == RuntimeMode::Hosted {
        MAX_HOSTED_BASIN_JOB_STEPS
    } else {
        MAX_RIVER_NETWORK_STEPS
    };

    let mut spec = request.spec;
    let available_steps = spec.run_infiltration_m.len();
    let effective_steps = match request.horizon_steps {
        Some(h) if h == 0 || h > max_steps => {
            return Err(unprocessable(format!(
                "horizon_steps {h} must be within 1..={max_steps}"
            )));
        }
        Some(h) if h > available_steps => {
            return Err(unprocessable(format!(
                "horizon_steps {h} exceeds provided forcing length {available_steps}"
            )));
        }
        Some(h) => h,
        None => {
            if available_steps == 0 || available_steps > max_steps {
                return Err(unprocessable(format!(
                    "run_infiltration_m length {available_steps} must be within 1..={max_steps}"
                )));
            }
            available_steps
        }
    };

    if effective_steps < available_steps {
        spec.run_infiltration_m.truncate(effective_steps);
        spec.run_pet_m.truncate(effective_steps);
        spec.run_runoff_q_m3_s.truncate(effective_steps);
        if let Some(series) = spec.downstream_stage_series_m.as_mut() {
            series.truncate(effective_steps);
        }
        if let Some(rain) = spec.run_surface_rain_m_per_s.as_mut() {
            rain.truncate(effective_steps);
        }
        for release in &mut spec.controlled_releases {
            release.release_m3_per_s.truncate(effective_steps);
        }
    }

    if let Some(scale) = request.storm_scale
        && (scale - 1.0).abs() > f64::EPSILON
    {
        for step in &mut spec.run_infiltration_m {
            for val in step {
                *val *= scale;
            }
        }
        for step in &mut spec.run_runoff_q_m3_s {
            for branch in step {
                for val in branch {
                    *val *= scale;
                }
            }
        }
        if let Some(rain) = spec.run_surface_rain_m_per_s.as_mut() {
            for step in rain {
                for val in step {
                    *val *= scale;
                }
            }
        }
    }

    let cell_count = spec.terrain.cells().len();
    if cell_count > state.config.limits.max_job_cells {
        return Err(unprocessable(format!(
            "terrain cell count {cell_count} exceeds job limit {}",
            state.config.limits.max_job_cells
        )));
    }
    let total_reach_cells: usize = spec.network.branches.iter().map(|b| b.cells.len()).sum();
    let workload = total_reach_cells
        .max(spec.network.branches.len())
        .saturating_mul(effective_steps);
    if workload > MAX_RIVER_NETWORK_WORKLOAD {
        return Err(unprocessable(format!(
            "river-network workload {workload} exceeds maximum {MAX_RIVER_NETWORK_WORKLOAD}"
        )));
    }

    let timeout_secs = state.config.limits.job_timeout_secs;
    let record = state.basin_jobs.submit(
        Arc::clone(&state.river_network_semaphore),
        spec,
        timeout_secs,
    );
    Ok((StatusCode::ACCEPTED, Json(record)))
}

async fn get_basin_job(
    State(state): State<ApiState>,
    headers: axum::http::HeaderMap,
    Path(job_id): Path<String>,
) -> Result<Json<BasinJobRecord>, (StatusCode, Json<ErrorResponse>)> {
    if !state.config.features.allow_async_jobs && !has_internal_token(&headers) {
        return Err(forbidden(
            "async 1D basin jobs are disabled on this server",
        ));
    }
    state
        .basin_jobs
        .get(&job_id)
        .map(Json)
        .ok_or_else(|| not_found(format!("basin job {job_id} not found")))
}

async fn delete_basin_job(
    State(state): State<ApiState>,
    headers: axum::http::HeaderMap,
    Path(job_id): Path<String>,
) -> Result<Json<BasinJobRecord>, (StatusCode, Json<ErrorResponse>)> {
    if !state.config.features.allow_async_jobs && !has_internal_token(&headers) {
        return Err(forbidden(
            "async 1D basin jobs are disabled on this server",
        ));
    }
    state
        .basin_jobs
        .cancel(&job_id)
        .map(Json)
        .ok_or_else(|| not_found(format!("basin job {job_id} not found")))
}

fn unprocessable(message: String) -> (StatusCode, Json<ErrorResponse>) {
    (
        StatusCode::UNPROCESSABLE_ENTITY,
        Json(ErrorResponse { error: message }),
    )
}

fn forbidden(message: &str) -> (StatusCode, Json<ErrorResponse>) {
    (
        StatusCode::FORBIDDEN,
        Json(ErrorResponse {
            error: message.to_owned(),
        }),
    )
}

fn not_found(message: String) -> (StatusCode, Json<ErrorResponse>) {
    (
        StatusCode::NOT_FOUND,
        Json(ErrorResponse { error: message }),
    )
}

fn internal_error<E: std::fmt::Display>(error: E) -> (StatusCode, Json<ErrorResponse>) {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(ErrorResponse {
            error: error.to_string(),
        }),
    )
}

/// CLI arguments for `arus-api`.
#[derive(Debug, clap::Parser)]
#[command(name = "arus-api", about = "ARUS public HTTP API server")]
pub struct ApiArgs {
    /// Archive directory containing persisted runs and outlook blobs.
    #[arg(long, default_value = "data/runs")]
    pub archive: PathBuf,
    /// Optional public source catalog JSON file served at `/api/v1/catalog/sources`.
    #[arg(long, default_value = "catalog/sources.json")]
    pub catalog: PathBuf,
    /// Optional server runtime config JSON file (feature toggles, default view, limits).
    #[arg(long)]
    pub config: Option<PathBuf>,
    /// Optional runtime mode preset (`local`, `hosted`, `workstation`).
    #[arg(long, value_enum)]
    pub mode: Option<RuntimeMode>,
    /// Optional directory containing published basin context JSON files served at `/api/v1/context`.
    #[arg(long)]
    pub context_dir: Option<PathBuf>,
    /// Socket address to bind.
    #[arg(long, default_value = "127.0.0.1:8080")]
    pub bind: String,
}

#[cfg(test)]
mod job_queue_tests {
    use super::*;
    use crate::sim::JobStatus;

    #[tokio::test]
    async fn async_job_completes_and_populates_run_cache() -> Result<(), String> {
        let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
        let state = ApiState::open(dir.path()).map_err(|e| e.to_string())?;

        let req: CreateSimulationRequest = serde_json::from_str(
            r#"{"cols":8,"rows":8,"dx_m":50.0,"rainfall_mm_per_hr":80.0,"duration_s":30.0}"#,
        )
        .map_err(|e| e.to_string())?;

        let submitted = state
            .jobs
            .submit(Arc::clone(&state.interactive), req)
            .map_err(|(_, m)| m)?;
        assert_eq!(submitted.status, JobStatus::Queued);

        let mut final_rec = submitted.clone();
        for _ in 0..100 {
            if let Some(rec) = state.jobs.get(&submitted.job_id) {
                final_rec = rec;
                if matches!(
                    final_rec.status,
                    JobStatus::Completed | JobStatus::Failed | JobStatus::Cancelled
                ) {
                    break;
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }

        assert_eq!(final_rec.status, JobStatus::Completed);
        assert!((final_rec.progress_pct - 100.0).abs() < 1e-3);
        let summary = final_rec
            .summary
            .as_ref()
            .ok_or_else(|| "missing summary on completed job".to_owned())?;
        assert!(summary.budget_assessment.passed);
        assert!(state.interactive.get(&final_rec.run_id).is_some());
        Ok(())
    }

    #[tokio::test]
    async fn hosted_config_enforces_feature_toggles_with_403() -> Result<(), String> {
        use axum::http::Request;
        use tower::ServiceExt;

        let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
        let state = ApiState::open(dir.path())
            .map_err(|e| e.to_string())?
            .with_config(ServerConfig::hosted_default());
        let app = router(state);

        // GET /api/v1/config returns hosted mode and feature flags
        let cfg_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/config")
                    .body(Body::empty())
                    .map_err(|e| e.to_string())?,
            )
            .await
            .map_err(|e| e.to_string())?;
        assert_eq!(cfg_resp.status(), StatusCode::OK);

        // POST /api/v1/jobs returns 403 Forbidden under hosted default config
        let job_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/jobs")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        r#"{"cols":8,"rows":8,"dx_m":50.0,"rainfall_mm_per_hr":80.0,"duration_s":30.0}"#,
                    ))
                    .map_err(|e| e.to_string())?,
            )
            .await
            .map_err(|e| e.to_string())?;
        assert_eq!(job_resp.status(), StatusCode::FORBIDDEN);

        // POST /api/v1/export/mp4 returns 403 Forbidden under hosted default config
        let mp4_resp = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/export/mp4")
                    .body(Body::from(vec![0u8; 8]))
                    .map_err(|e| e.to_string())?,
            )
            .await
            .map_err(|e| e.to_string())?;
        assert_eq!(mp4_resp.status(), StatusCode::FORBIDDEN);
        Ok(())
    }

    #[tokio::test]
    async fn physics_toggles_content_hash_cache_and_compression_guard_work() -> Result<(), String> {
        let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
        let state = ApiState::open(dir.path()).map_err(|e| e.to_string())?;

        // 1. Over-compressed 168h over 360s (> 240x) must return 422 instead of truncating mass
        let mut too_compressed: CreateSimulationRequest =
            serde_json::from_str(r#"{"cols":6,"rows":6,"dx_m":50.0,"duration_s":360.0}"#)
                .map_err(|e| e.to_string())?;
        too_compressed.hourly_rain_mm = vec![5.0; 168];
        let err = state
            .interactive
            .run_simulation(too_compressed, None)
            .await
            .err()
            .ok_or_else(|| "expected 422 for >240x time compression".to_owned())?;
        assert_eq!(err.0, 422);

        // 2. Identical request hits content-hash cache and returns same run_id
        let base_req: CreateSimulationRequest = serde_json::from_str(
            r#"{"cols":6,"rows":6,"dx_m":50.0,"rainfall_mm_per_hr":80.0,"duration_s":30.0,"start_dry":false}"#,
        )
        .map_err(|e| e.to_string())?;
        let first = state
            .interactive
            .run_simulation(base_req.clone(), None)
            .await
            .map_err(|(_, m)| m)?;
        let second = state
            .interactive
            .run_simulation(base_req.clone(), None)
            .await
            .map_err(|(_, m)| m)?;
        assert_eq!(first.summary.run_id, second.summary.run_id);

        // 3. start_dry: true produces 0.0 m at t = 0 and a distinct cache entry
        let mut dry_req = base_req;
        dry_req.start_dry = true;
        let dry_run = state
            .interactive
            .run_simulation(dry_req, None)
            .await
            .map_err(|(_, m)| m)?;
        assert_ne!(dry_run.summary.run_id, first.summary.run_id);
        let max_t0_dry = dry_run.series.frames[0]
            .depth_m
            .iter()
            .copied()
            .fold(0.0_f32, f32::max);
        assert!(max_t0_dry < 1e-6);
        assert!(dry_run.summary.budget_assessment.passed);
        Ok(())
    }

    #[tokio::test]
    async fn hourly_forcing_preserves_flash_spike_and_recession() -> Result<(), String> {
        let state = ApiState::open(std::path::Path::new("/tmp/arus-flash-test-empty"))
            .map_err(|e| e.to_string())?;
        let mut hourly = vec![0.0_f64; 72];
        hourly[10] = 65.0; // Single 1-hour convective cloudburst inside a 3-day run
        let mut req: CreateSimulationRequest = serde_json::from_str(
            r#"{"cols":8,"rows":8,"dx_m":60.0,"rainfall_mm_per_hr":0.0,"duration_s":1200.0,"drainage_mm_per_hr":4.0,"evaporation_mm_per_day":4.0,"start_dry":true}"#,
        )
        .map_err(|e| e.to_string())?;
        req.hourly_rain_mm = hourly;
        let sim = state
            .interactive
            .run_simulation(req, None)
            .await
            .map_err(|(_, m)| m)?;
        assert!(sim.summary.budget_assessment.passed);
        let peak_m = sim
            .series
            .envelope
            .max_depth_m
            .iter()
            .copied()
            .fold(0.0_f32, f32::max);
        let final_m = sim
            .series
            .frames
            .last()
            .map(|f| f.depth_m.iter().copied().fold(0.0_f32, f32::max))
            .unwrap_or(0.0);
        assert!(
            peak_m > 0.10 && final_m < peak_m * 0.80,
            "expected flash spike + recession: peak={peak_m:.4} m, final={final_m:.4} m"
        );
        Ok(())
    }

    #[tokio::test]
    async fn coastal_sea_outfall_drains_sloped_shoreline() -> Result<(), String> {
        let state = ApiState::open(std::path::Path::new("/tmp/arus-coast-test-empty"))
            .map_err(|e| e.to_string())?;
        let (cols, rows) = (10usize, 8usize);
        // Columns 0..2 are masked sea (None); columns 2..10 slope gently upward from 1 m to 8 m
        let mut elevs = Vec::with_capacity(cols * rows);
        for _r in 0..rows {
            for c in 0..cols {
                if c < 2 {
                    elevs.push(None);
                } else {
                    elevs.push(Some((c - 1) as f64));
                }
            }
        }
        let mut req: CreateSimulationRequest = serde_json::from_str(
            r#"{"cols":10,"rows":8,"dx_m":100.0,"rainfall_mm_per_hr":0.0,"duration_s":600.0,"drainage_mm_per_hr":2.0,"evaporation_mm_per_day":3.0,"start_dry":true,"tide_mode":"off"}"#,
        )
        .map_err(|e| e.to_string())?;
        req.terrain_elevations_m = Some(elevs);
        req.terrain_provenance = Some(arus_api_types::TerrainProvenance::from_source(
            "BrowserTerrariumScreening",
        ));
        req.hourly_rain_mm = vec![8.0; 24];
        let sim = state
            .interactive
            .run_simulation(req, None)
            .await
            .map_err(|(_, m)| m)?;
        assert!(sim.summary.budget_assessment.passed);
        let last = sim.series.frames.last().ok_or("missing final frame")?;
        let max_shore = (0..rows)
            .map(|r| last.depth_m[r * cols + 2])
            .fold(0.0_f32, f32::max);
        assert!(
            max_shore < 0.05,
            "shoreline cells should drain into masked sea instead of piling up: max_shore={max_shore:.4} m"
        );
        Ok(())
    }

    #[tokio::test]
    async fn checkpoint_resume_matches_uninterrupted_run() -> Result<(), String> {
        let state = ApiState::open(std::path::Path::new("/tmp/arus-ckpt-test-empty"))
            .map_err(|e| e.to_string())?;
        let base_json = r#"{"cols":12,"rows":12,"dx_m":100.0,"rainfall_mm_per_hr":80.0,"hyetograph":"uniform","duration_s":240.0,"drainage_mm_per_hr":1.0,"evaporation_mm_per_day":3.0,"start_dry":true,"tide_mode":"off","land":{"kind":"modified-green-ampt","suction_m":0.15,"conductivity_m_per_s":0.0000003,"maximum_deficit":0.05}}"#;
        let full_req: CreateSimulationRequest =
            serde_json::from_str(base_json).map_err(|e| e.to_string())?;
        let full_sim = state
            .interactive
            .run_simulation(full_req, None)
            .await
            .map_err(|(_, m)| m)?;
        assert!(!full_sim.checkpoint_bin.is_empty());

        let mut half1: CreateSimulationRequest =
            serde_json::from_str(base_json).map_err(|e| e.to_string())?;
        half1.duration_s = 120.0;
        let sim1 = state
            .interactive
            .run_simulation(half1, None)
            .await
            .map_err(|(_, m)| m)?;
        assert!(!sim1.checkpoint_bin.is_empty());

        let mut half2: CreateSimulationRequest =
            serde_json::from_str(base_json).map_err(|e| e.to_string())?;
        half2.duration_s = 120.0;
        half2.resume_checkpoint_run_id = Some(sim1.summary.run_id.clone());
        let sim2 = state
            .interactive
            .run_simulation(half2, None)
            .await
            .map_err(|(_, m)| m)?;

        let d_full = &full_sim.series.frames.last().ok_or("missing full frame")?.depth_m;
        let d_split = &sim2.series.frames.last().ok_or("missing split frame")?.depth_m;
        let max_diff = d_full
            .iter()
            .zip(d_split.iter())
            .map(|(a, b)| (a - b).abs())
            .fold(0.0_f32, f32::max);
        assert!(
            max_diff < 1e-4,
            "checkpoint resume must match uninterrupted run: max_diff={max_diff:.6} m"
        );
        Ok(())
    }

    #[tokio::test]
    async fn list_live_basins_reports_resolution_and_tier() -> Result<(), String> {
        let root = std::env::temp_dir().join(format!(
            "arus-live-basins-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let urban_dir = root.join("live").join("metro-core");
        let regional_dir = root.join("live").join("river-basin");
        std::fs::create_dir_all(&urban_dir).map_err(|e| e.to_string())?;
        std::fs::create_dir_all(&regional_dir).map_err(|e| e.to_string())?;
        std::fs::write(
            urban_dir.join("grid.json"),
            r#"{"metadata":{"cols":512,"rows":512,"dx_m":30.0,"wgs84_bounds":[10.0,20.0,10.2,20.2]}}"#,
        )
        .map_err(|e| e.to_string())?;
        std::fs::write(urban_dir.join("frames.bin"), b"stub").map_err(|e| e.to_string())?;
        std::fs::write(
            regional_dir.join("grid.json"),
            r#"{"tier":"regional","metadata":{"cols":120,"rows":100,"dx_m":500.0,"wgs84_bounds":[9.0,19.0,11.0,21.0]}}"#,
        )
        .map_err(|e| e.to_string())?;
        std::fs::write(regional_dir.join("frames.bin"), b"stub").map_err(|e| e.to_string())?;

        let mut state = ApiState::open(std::path::Path::new("/tmp/arus-live-basins-store"))
            .map_err(|e| e.to_string())?;
        state.context_dir = Some(root.clone());

        let resp = list_live_basins(State(state)).await;
        let bytes = axum::body::to_bytes(resp.into_body(), 1024 * 64)
            .await
            .map_err(|e| e.to_string())?;
        let body: serde_json::Value =
            serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
        let _ = std::fs::remove_dir_all(&root);

        let meta = body
            .get("meta")
            .and_then(|v| v.as_array())
            .ok_or("missing meta array")?;
        assert_eq!(meta.len(), 2);
        assert_eq!(meta[0]["id"], "metro-core");
        assert_eq!(meta[0]["dx_m"], 30.0);
        assert_eq!(meta[0]["cols"], 512);
        assert_eq!(meta[0]["rows"], 512);
        assert_eq!(meta[0]["tier"], "urban-2d");
        assert_eq!(meta[1]["id"], "river-basin");
        assert_eq!(meta[1]["dx_m"], 500.0);
        assert_eq!(meta[1]["cols"], 120);
        assert_eq!(meta[1]["rows"], 100);
        assert_eq!(meta[1]["tier"], "regional");
        Ok(())
    }

    #[tokio::test]
    async fn atlas_hydro_supports_missing_404_and_weak_etag_304() -> Result<(), String> {
        let base = std::env::temp_dir().join(format!(
            "arus-atlas-hydro-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let store_dir = base.join("store");
        let context_dir = base.join("context");
        std::fs::create_dir_all(&context_dir).map_err(|e| e.to_string())?;

        // 1. No context_dir -> 404
        let state_none = ApiState::open(&store_dir).map_err(|e| e.to_string())?;
        let resp_none = get_atlas_hydro(State(state_none), axum::http::HeaderMap::new()).await;
        assert_eq!(resp_none.status(), StatusCode::NOT_FOUND);

        // 2. context_dir present but compiled atlas absent -> 404
        let mut state = ApiState::open(&store_dir).map_err(|e| e.to_string())?;
        state.context_dir = Some(context_dir.clone());
        let resp_missing =
            get_atlas_hydro(State(state.clone()), axum::http::HeaderMap::new()).await;
        assert_eq!(resp_missing.status(), StatusCode::NOT_FOUND);

        // 3. Present under context_dir/river-atlas/compiled/ -> 200 with W/ ETag
        let compiled = context_dir.join("river-atlas").join("compiled");
        std::fs::create_dir_all(&compiled).map_err(|e| e.to_string())?;
        let payload = r#"{"type":"FeatureCollection","features":[]}"#;
        std::fs::write(compiled.join("hydro-corridors.geojson"), payload)
            .map_err(|e| e.to_string())?;

        let resp_ok = get_atlas_hydro(State(state.clone()), axum::http::HeaderMap::new()).await;
        assert_eq!(resp_ok.status(), StatusCode::OK);
        assert_eq!(
            resp_ok
                .headers()
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok()),
            Some("application/geo+json")
        );
        let etag = resp_ok
            .headers()
            .get(header::ETAG)
            .and_then(|v| v.to_str().ok())
            .ok_or("missing ETag header")?
            .to_owned();
        assert!(etag.starts_with("W/\""), "expected weak ETag, got {etag}");
        let body = axum::body::to_bytes(resp_ok.into_body(), 1024 * 64)
            .await
            .map_err(|e| e.to_string())?;
        assert_eq!(body.as_ref(), payload.as_bytes());

        // 4. Matching If-None-Match -> 304 Not Modified with empty body
        let mut inm_headers = axum::http::HeaderMap::new();
        inm_headers.insert(
            header::IF_NONE_MATCH,
            etag.parse().map_err(|_| "invalid etag header value")?,
        );
        let resp_304 = get_atlas_hydro(State(state.clone()), inm_headers).await;
        assert_eq!(resp_304.status(), StatusCode::NOT_MODIFIED);
        let body_304 = axum::body::to_bytes(resp_304.into_body(), 1024)
            .await
            .map_err(|e| e.to_string())?;
        assert!(body_304.is_empty());

        // 5. Non-matching If-None-Match -> 200 OK
        let mut stale_headers = axum::http::HeaderMap::new();
        stale_headers.insert(
            header::IF_NONE_MATCH,
            "W/\"stale\""
                .parse()
                .map_err(|_| "invalid stale etag header value")?,
        );
        let resp_stale = get_atlas_hydro(State(state), stale_headers).await;
        assert_eq!(resp_stale.status(), StatusCode::OK);

        let _ = std::fs::remove_dir_all(&base);
        Ok(())
    }

    #[tokio::test]
    async fn atlas_query_checks_corridor_miss_invalid_and_byod_404() -> Result<(), String> {
        let base = std::env::temp_dir().join(format!(
            "arus-atlas-query-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let store_dir = base.join("store");
        let context_dir = base.join("context");
        std::fs::create_dir_all(&context_dir).map_err(|e| e.to_string())?;

        // 1. BYOD: absent file -> 404
        let mut state = ApiState::open(&store_dir).map_err(|e| e.to_string())?;
        state.context_dir = Some(context_dir.clone());
        let resp_404 = get_atlas_query(
            State(state.clone()),
            Query(AtlasQueryParams { lat: 10.0, lon: 20.0 }),
        )
        .await;
        assert_eq!(resp_404.status(), StatusCode::NOT_FOUND);

        // 2. Invalid coordinates -> 400
        let resp_400 = get_atlas_query(
            State(state.clone()),
            Query(AtlasQueryParams { lat: 95.0, lon: 20.0 }),
        )
        .await;
        assert_eq!(resp_400.status(), StatusCode::BAD_REQUEST);

        // 3. Populate minimal corridor + centerline
        let compiled = context_dir.join("river-atlas").join("compiled");
        std::fs::create_dir_all(&compiled).map_err(|e| e.to_string())?;
        let geo = r#"{
          "type": "FeatureCollection",
          "features": [
            {
              "type": "Feature",
              "properties": {
                "feature_type": "corridor",
                "river_id": 7,
                "reach_id": 42,
                "river_name": "Sample River",
                "width_m": 120.0
              },
              "geometry": {
                "type": "Polygon",
                "coordinates": [[[20.0, 10.0], [20.02, 10.0], [20.02, 10.02], [20.0, 10.02], [20.0, 10.0]]]
              }
            },
            {
              "type": "Feature",
              "properties": {
                "feature_type": "centerline",
                "river_id": 7,
                "reach_id": 42,
                "river_name": "Sample River",
                "width_m": 120.0
              },
              "geometry": {
                "type": "LineString",
                "coordinates": [[20.0, 10.01], [20.02, 10.01]]
              }
            }
          ]
        }"#;
        std::fs::write(compiled.join("hydro-corridors.geojson"), geo)
            .map_err(|e| e.to_string())?;

        // Inside corridor hit
        let resp_hit = get_atlas_query(
            State(state.clone()),
            Query(AtlasQueryParams { lat: 10.01, lon: 20.01 }),
        )
        .await;
        assert_eq!(resp_hit.status(), StatusCode::OK);
        let hit_bytes = axum::body::to_bytes(resp_hit.into_body(), 1024 * 16)
            .await
            .map_err(|e| e.to_string())?;
        let hit: serde_json::Value =
            serde_json::from_slice(&hit_bytes).map_err(|e| e.to_string())?;
        assert_eq!(hit["found"], true);
        assert_eq!(hit["in_corridor"], true);
        assert_eq!(hit["reach_id"], 42);
        assert_eq!(hit["river_name"], "Sample River");
        assert_eq!(hit["width_m"], 120.0);

        // Far outside corridor miss
        let resp_miss = get_atlas_query(
            State(state),
            Query(AtlasQueryParams { lat: 12.0, lon: 22.0 }),
        )
        .await;
        assert_eq!(resp_miss.status(), StatusCode::OK);
        let miss_bytes = axum::body::to_bytes(resp_miss.into_body(), 1024 * 16)
            .await
            .map_err(|e| e.to_string())?;
        let miss: serde_json::Value =
            serde_json::from_slice(&miss_bytes).map_err(|e| e.to_string())?;
        assert_eq!(miss["found"], false);
        assert_eq!(miss["in_corridor"], false);

        let _ = std::fs::remove_dir_all(&base);
        Ok(())
    }

    #[tokio::test]
    async fn atlas_query_returns_containing_reach_centerline_distance_at_confluence()
    -> Result<(), String> {
        let base = std::env::temp_dir().join(format!(
            "arus-atlas-confluence-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let store_dir = base.join("store");
        let context_dir = base.join("context");
        let compiled = context_dir.join("river-atlas").join("compiled");
        std::fs::create_dir_all(&compiled).map_err(|e| e.to_string())?;

        // Two adjacent reaches meeting near (20.01, 10.00):
        // Query point (lon=20.01, lat=10.002) is inside reach 101's corridor.
        // Reach 101's centerline runs at lat=10.004 (~222.6 m away).
        // Reach 102's centerline runs at lat=10.0019 (~11.1 m away — much closer!).
        // Query MUST return reach 101's distance (~222.6 m), NOT reach 102's (~11.1 m) and NOT 0.0.
        let geo = r#"{
          "type": "FeatureCollection",
          "features": [
            {
              "type": "Feature",
              "properties": { "feature_type": "corridor", "river_id": 1, "reach_id": 101, "river_name": "Main Stem", "width_m": 400.0 },
              "geometry": { "type": "Polygon", "coordinates": [[[20.0, 10.0], [20.02, 10.0], [20.02, 10.008], [20.0, 10.008], [20.0, 10.0]]] }
            },
            {
              "type": "Feature",
              "properties": { "feature_type": "centerline", "river_id": 1, "reach_id": 101, "river_name": "Main Stem", "width_m": 400.0 },
              "geometry": { "type": "LineString", "coordinates": [[20.0, 10.004], [20.02, 10.004]] }
            },
            {
              "type": "Feature",
              "properties": { "feature_type": "centerline", "river_id": 2, "reach_id": 102, "river_name": "Tributary", "width_m": 80.0 },
              "geometry": { "type": "LineString", "coordinates": [[20.0, 10.0019], [20.02, 10.0019]] }
            },
            {
              "type": "Feature",
              "properties": { "feature_type": "corridor", "river_id": 3, "reach_id": 103, "river_name": "Orphan Corridor", "width_m": 60.0 },
              "geometry": { "type": "Polygon", "coordinates": [[[21.0, 10.0], [21.02, 10.0], [21.02, 10.02], [21.0, 10.02], [21.0, 10.0]]] }
            }
          ]
        }"#;
        std::fs::write(compiled.join("hydro-corridors.geojson"), geo)
            .map_err(|e| e.to_string())?;

        let mut state = ApiState::open(&store_dir).map_err(|e| e.to_string())?;
        state.context_dir = Some(context_dir.clone());

        let resp = get_atlas_query(
            State(state.clone()),
            Query(AtlasQueryParams { lat: 10.002, lon: 20.01 }),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(resp.into_body(), 1024 * 16)
            .await
            .map_err(|e| e.to_string())?;
        let val: serde_json::Value = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
        assert_eq!(val["in_corridor"], true);
        assert_eq!(val["reach_id"], 101);
        let d = val["distance_m"].as_f64().ok_or("expected numeric distance_m")?;
        assert!(
            (d - 222.64).abs() < 2.0,
            "expected distance to reach 101 centerline (~222.6 m), got {d}"
        );

        // Corridor without any matching centerline -> distance_m must be null, never fake 0.0
        let resp_orphan = get_atlas_query(
            State(state),
            Query(AtlasQueryParams { lat: 10.01, lon: 21.01 }),
        )
        .await;
        assert_eq!(resp_orphan.status(), StatusCode::OK);
        let ob = axum::body::to_bytes(resp_orphan.into_body(), 1024 * 16)
            .await
            .map_err(|e| e.to_string())?;
        let ov: serde_json::Value = serde_json::from_slice(&ob).map_err(|e| e.to_string())?;
        assert_eq!(ov["in_corridor"], true);
        assert_eq!(ov["reach_id"], 103);
        assert!(ov["distance_m"].is_null(), "expected null distance_m, got {ov}");

        let _ = std::fs::remove_dir_all(&base);
        Ok(())
    }

    #[tokio::test]
    async fn compare_and_river_network_enforce_pre_body_auth_and_workload_caps()
    -> Result<(), String> {
        use arus_domain::{GridSpec, SpatialReference};
        use arus_hydraulics::{GroundwaterSpec, HydraulicGeometryConfig, extract_river_network};
        use axum::http::Request;
        use tower::ServiceExt;

        let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
        let mut restricted_cfg = ServerConfig::hosted_default();
        restricted_cfg.features.allow_simulation = false;
        restricted_cfg.features.allow_interventions = true;
        let restricted_state = ApiState::open(dir.path())
            .map_err(|e| e.to_string())?
            .with_config(restricted_cfg);
        let restricted_app = router(restricted_state);

        // 1. POST /api/v1/compare is blocked with 403 when allow_simulation == false.
        let compare_resp = restricted_app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/compare")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        r#"{"cols":8,"rows":8,"dx_m":50.0,"rainfall_mm_per_hr":80.0,"duration_s":30.0,"interventions":[{"kind":"raise_levee","min_col":1,"max_col":2,"min_row":1,"max_row":2,"delta_m":1.0}]}"#,
                    ))
                    .map_err(|e| e.to_string())?,
            )
            .await
            .map_err(|e| e.to_string())?;
        assert_eq!(compare_resp.status(), StatusCode::FORBIDDEN);

        // 2. Pre-body auth: invalid JSON payload still returns 403 (auth runs before body parse).
        for uri in [
            "/api/v1/river-network/run",
            "/api/v1/river-network/extract",
            "/api/v1/jobs",
        ] {
            let resp = restricted_app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri(uri)
                        .header("content-type", "application/json")
                        .body(Body::from("not valid json {{{"))
                        .map_err(|e| e.to_string())?,
                )
                .await
                .map_err(|e| e.to_string())?;
            assert_eq!(
                resp.status(),
                StatusCode::FORBIDDEN,
                "expected 403 before JSON parse on {uri}"
            );
        }

        // 3. POST /api/v1/river-network/run rejects run_infiltration_m.len() > 168 with 422.
        let open_state = ApiState::open(dir.path()).map_err(|e| e.to_string())?;
        let open_app = router(open_state);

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
                cells[r * cols + c] = Some((40.0 - 2.5 * c as f64 + 3.0 * d).max(1.0));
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
            "cap-test",
            cells,
        )
        .map_err(|e| e.to_string())?;
        let cfg = HydraulicGeometryConfig {
            min_drainage_area_km2: 10.0,
            ..HydraulicGeometryConfig::default()
        };
        let network = extract_river_network(&terrain, &cfg).map_err(|e| e.to_string())?;
        let n_2d = cols * rows;
        let z_vals: Vec<f64> = terrain.cells().iter().map(|z| z.unwrap_or(0.0)).collect();
        let over_steps = MAX_RIVER_NETWORK_STEPS + 1;
        let spec = RiverNetworkSpec {
            terrain,
            groundwater: GroundwaterSpec {
                aquifer_bottom_m: z_vals.iter().map(|&z| z - 12.0).collect(),
                specific_yield: vec![0.15; n_2d],
                hydraulic_conductivity_m_per_s: vec![2e-4; n_2d],
                surface_leakance_per_s: vec![1e-6; n_2d],
                recharge_fraction: 1.0,
                initial_head_m: Some(z_vals.iter().map(|&z| z - 1.5).collect()),
                constant_head_m: None,
                allow_losing_seepage: false,
                step_interval_s: 0.0,
                root_zone: None,
            },
            network,
            downstream_stage_m: 12.0,
            coastal_hat_m: None,
            bank_interfaces: Vec::new(),
            signed_interface_q_m3_s: Vec::new(),
            max_substep_s: None,
            spin_up_infiltration_m: Vec::new(),
            spin_up_pet_m: Vec::new(),
            spin_up_dt_s: 86_400.0,
            run_infiltration_m: vec![vec![0.0; n_2d]; over_steps],
            run_pet_m: vec![vec![0.0; n_2d]; over_steps],
            run_runoff_q_m3_s: Vec::new(),
            run_dt_s: 3_600.0,
            junction_sync_dt_s: None,
            downstream_stage_series_m: None,
            enable_trunk_floodplain_spill: false,
            probe_cells: Vec::new(),
            controlled_releases: Vec::new(),
            initial_checkpoint: None,
            surface_frame_stride_steps: None,
            run_surface_rain_m_per_s: None,
            initial_stage_anchors: Vec::new(),
        };
        let body_bytes = serde_json::to_vec(&spec).map_err(|e| e.to_string())?;
        let run_resp = open_app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/river-network/run")
                    .header("content-type", "application/json")
                    .body(Body::from(body_bytes))
                    .map_err(|e| e.to_string())?,
            )
            .await
            .map_err(|e| e.to_string())?;
        assert_eq!(run_resp.status(), StatusCode::UNPROCESSABLE_ENTITY);
        Ok(())
    }

    #[tokio::test]
    async fn get_config_emits_capability_and_budget_fields() -> Result<(), String> {
        use axum::http::Request;
        use tower::ServiceExt;

        let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
        let state = ApiState::open(dir.path()).map_err(|e| e.to_string())?;
        let app = router(state);

        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/api/v1/config")
                    .body(Body::empty())
                    .map_err(|e| e.to_string())?,
            )
            .await
            .map_err(|e| e.to_string())?;
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(resp.into_body(), 1024 * 64)
            .await
            .map_err(|e| e.to_string())?;
        let val: serde_json::Value =
            serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
        assert_eq!(val["max_project_count"], 2);
        assert_eq!(val["max_resident_slots"], 2);
        assert_eq!(val["max_running_simulations"], 1);
        assert_eq!(val["max_frame_cache_bytes"], 128 * 1024 * 1024);
        assert_eq!(val["max_gpu_bytes"], 64 * 1024 * 1024);
        assert_eq!(val["max_sim_cells_webgpu"], 65_536);
        assert_eq!(val["max_sim_cells_server"], 16_384);
        assert_eq!(val["allow_prescribed_bed_events"], false);
        assert_eq!(val["compute_backend"], "webgpu-wasm");
        // Existing fields remain intact.
        assert_eq!(val["schema_version"], 1);
        assert!(val.get("features").is_some());
        assert!(val.get("limits").is_some());
        Ok(())
    }

    #[tokio::test]
    async fn telemetry_error_enforces_rate_limit_and_size_cap() -> Result<(), String> {
        use axum::http::Request;
        use tower::ServiceExt;

        let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
        let state = ApiState::open(dir.path()).map_err(|e| e.to_string())?;
        let app = router(state);

        // First 30 telemetry writes succeed with 204; 31st is rate-limited with 429.
        for i in 0..TELEMETRY_MAX_REQUESTS_PER_WINDOW {
            let resp = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/api/v1/telemetry/error")
                        .header("content-type", "application/json")
                        .body(Body::from(format!(
                            r#"{{"kind":"js","message":"err-{i}"}}"#
                        )))
                        .map_err(|e| e.to_string())?,
                )
                .await
                .map_err(|e| e.to_string())?;
            assert_eq!(resp.status(), StatusCode::NO_CONTENT);
        }
        let limited_resp = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/telemetry/error")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"kind":"js","message":"over-limit"}"#))
                    .map_err(|e| e.to_string())?,
            )
            .await
            .map_err(|e| e.to_string())?;
        assert_eq!(limited_resp.status(), StatusCode::TOO_MANY_REQUESTS);

        // Verify 5 MiB cap/rotation on client-errors.jsonl.
        let log_path = dir.path().join("client-errors.jsonl");
        let existing = vec![b'x'; (TELEMETRY_MAX_LOG_BYTES as usize) - 10];
        std::fs::write(&log_path, &existing).map_err(|e| e.to_string())?;
        let line = "{\"kind\":\"js\",\"message\":\"rotates-file\"}\n";
        append_telemetry_line(&log_path, line, TELEMETRY_MAX_LOG_BYTES);
        let new_len = std::fs::metadata(&log_path)
            .map_err(|e| e.to_string())?
            .len();
        assert!(
            new_len <= TELEMETRY_MAX_LOG_BYTES,
            "telemetry log exceeded 5 MiB cap: {new_len}"
        );
        assert_eq!(new_len, line.len() as u64);
        assert!(dir.path().join("client-errors.jsonl.1").is_file());
        Ok(())
    }

    #[test]
    fn weather_point_cache_evicts_lru_within_byte_cap() {
        let cache = WeatherPointCache::new(1024, Duration::from_secs(60));
        let make_frame = |size: usize| {
            Arc::new(DecodedWeatherFrame {
                rgba: vec![1u8; size],
                width: 1,
                height: size / 4,
                channels: 4,
            })
        };

        let k1 = "2026-01-01T00:00:00Z#0".to_owned();
        let k2 = "2026-01-01T00:00:00Z#3".to_owned();
        let k3 = "2026-01-01T00:00:00Z#6".to_owned();

        cache.insert(k1.clone(), make_frame(400));
        cache.insert(k2.clone(), make_frame(400));
        assert_eq!(cache.len(), 2);
        assert_eq!(cache.total_bytes(), 800);

        // Touch k1 so k2 becomes the least-recently-used entry.
        assert!(cache.get(&k1).is_some());

        // Inserting 400 more bytes exceeds 1024 -> evicts k2, keeps k1 and k3.
        cache.insert(k3.clone(), make_frame(400));
        assert!(cache.total_bytes() <= 1024);
        assert_eq!(cache.total_bytes(), 800);
        assert!(cache.get(&k1).is_some());
        assert!(cache.get(&k2).is_none());
        assert!(cache.get(&k3).is_some());
    }

    #[tokio::test]
    async fn studio_module_assets_serve_embedded_js_and_404_unknown() -> Result<(), String> {
        use axum::http::Request;
        use tower::ServiceExt;

        let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
        let state = ApiState::open(dir.path()).map_err(|e| e.to_string())?;
        let app = router(state);

        let ok_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/assets/studio/core/events.js")
                    .body(Body::empty())
                    .map_err(|e| e.to_string())?,
            )
            .await
            .map_err(|e| e.to_string())?;
        assert_eq!(ok_resp.status(), StatusCode::OK);
        let content_type = ok_resp
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        assert!(
            content_type.starts_with("application/javascript"),
            "unexpected content-type: {content_type}"
        );
        let cache_control = ok_resp
            .headers()
            .get(header::CACHE_CONTROL)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        assert_eq!(cache_control, "no-cache");
        let body = axum::body::to_bytes(ok_resp.into_body(), 1024 * 64)
            .await
            .map_err(|e| e.to_string())?;
        let text = std::str::from_utf8(&body).map_err(|e| e.to_string())?;
        assert!(text.contains("createEventBus"));

        let webgl_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/assets/studio/render/webgl-flood.js")
                    .body(Body::empty())
                    .map_err(|e| e.to_string())?,
            )
            .await
            .map_err(|e| e.to_string())?;
        assert_eq!(webgl_resp.status(), StatusCode::OK);
        let webgl_ct = webgl_resp
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        assert!(
            webgl_ct.starts_with("application/javascript"),
            "unexpected content-type: {webgl_ct}"
        );
        let webgl_body = axum::body::to_bytes(webgl_resp.into_body(), 1024 * 128)
            .await
            .map_err(|e| e.to_string())?;
        let webgl_text = std::str::from_utf8(&webgl_body).map_err(|e| e.to_string())?;
        assert!(webgl_text.contains("createWebGLFloodRenderer"));

        let not_found_resp = app
            .oneshot(
                Request::builder()
                    .uri("/assets/studio/nope.js")
                    .body(Body::empty())
                    .map_err(|e| e.to_string())?,
            )
            .await
            .map_err(|e| e.to_string())?;
        assert_eq!(not_found_resp.status(), StatusCode::NOT_FOUND);
        Ok(())
    }

    fn build_synthetic_river_network_spec(steps: usize) -> Result<RiverNetworkSpec, String> {
        use arus_domain::{GridSpec, SpatialReference};
        use arus_hydraulics::{GroundwaterSpec, HydraulicGeometryConfig, extract_river_network};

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
                cells[r * cols + c] = Some((40.0 - 2.5 * c as f64 + 3.0 * d).max(1.0));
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
            "basin-job-test",
            cells,
        )
        .map_err(|e| e.to_string())?;
        let cfg = HydraulicGeometryConfig {
            min_drainage_area_km2: 10.0,
            ..HydraulicGeometryConfig::default()
        };
        let network = extract_river_network(&terrain, &cfg).map_err(|e| e.to_string())?;
        let n_2d = cols * rows;
        let z_vals: Vec<f64> = terrain.cells().iter().map(|z| z.unwrap_or(0.0)).collect();
        let runoff_step: Vec<Vec<f64>> = network
            .branches
            .iter()
            .map(|b| vec![0.5; b.cells.len()])
            .collect();
        Ok(RiverNetworkSpec {
            terrain,
            groundwater: GroundwaterSpec {
                aquifer_bottom_m: z_vals.iter().map(|&z| z - 12.0).collect(),
                specific_yield: vec![0.15; n_2d],
                hydraulic_conductivity_m_per_s: vec![2e-4; n_2d],
                surface_leakance_per_s: vec![1e-6; n_2d],
                recharge_fraction: 1.0,
                initial_head_m: Some(z_vals.iter().map(|&z| z - 1.5).collect()),
                constant_head_m: None,
                allow_losing_seepage: false,
                step_interval_s: 0.0,
                root_zone: None,
            },
            network,
            downstream_stage_m: 12.0,
            coastal_hat_m: None,
            bank_interfaces: Vec::new(),
            signed_interface_q_m3_s: Vec::new(),
            max_substep_s: None,
            spin_up_infiltration_m: Vec::new(),
            spin_up_pet_m: Vec::new(),
            spin_up_dt_s: 86_400.0,
            run_infiltration_m: vec![vec![0.0; n_2d]; steps],
            run_pet_m: vec![vec![0.0; n_2d]; steps],
            run_runoff_q_m3_s: vec![runoff_step; steps],
            run_dt_s: 3_600.0,
            junction_sync_dt_s: None,
            downstream_stage_series_m: None,
            enable_trunk_floodplain_spill: false,
            probe_cells: Vec::new(),
            controlled_releases: Vec::new(),
            initial_checkpoint: None,
            surface_frame_stride_steps: None,
            run_surface_rain_m_per_s: None,
            initial_stage_anchors: Vec::new(),
        })
    }

    #[tokio::test]
    async fn post_plan_applies_server_config_defaults_and_returns_decision() -> Result<(), String> {
        use arus_api_types::{ComputeBackend, FidelityLevel};
        use axum::http::Request;
        use tower::ServiceExt;

        let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
        let mut cfg = ServerConfig::default();
        cfg.max_sim_cells_webgpu = 65_536;
        cfg.allow_prescribed_bed_events = true;
        cfg.compute_backend = "workstation-cuda".to_owned();
        let state = ApiState::open(dir.path())
            .map_err(|e| e.to_string())?
            .with_config(cfg);
        let app = router(state);

        // 1. 15 km domain with local interventions -> L2 at 256x256 with coarse-cell warning.
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/plan")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        r#"{"domain_width_m":15000.0,"domain_height_m":15000.0,"has_local_interventions":true}"#,
                    ))
                    .map_err(|e| e.to_string())?,
            )
            .await
            .map_err(|e| e.to_string())?;
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(resp.into_body(), 1024 * 64)
            .await
            .map_err(|e| e.to_string())?;
        let decision: ExecutionPlanDecision =
            serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
        assert_eq!(decision.fidelity_level, FidelityLevel::L2LocalHydraulic2d);
        assert_eq!(decision.recommended_cols, 256);
        assert_eq!(decision.recommended_rows, 256);
        assert!(decision.effective_dx_m > 50.0);
        assert!(!decision.warnings.is_empty());

        // 2. Prescribed breach picks up CUDA & allow_prescribed_bed_events from ServerConfig.
        let l3_resp = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/plan")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        r#"{"domain_width_m":3000.0,"domain_height_m":3000.0,"target_dx_m":10.0,"has_prescribed_breach":true}"#,
                    ))
                    .map_err(|e| e.to_string())?,
            )
            .await
            .map_err(|e| e.to_string())?;
        assert_eq!(l3_resp.status(), StatusCode::OK);
        let l3_bytes = axum::body::to_bytes(l3_resp.into_body(), 1024 * 64)
            .await
            .map_err(|e| e.to_string())?;
        let l3_decision: ExecutionPlanDecision =
            serde_json::from_slice(&l3_bytes).map_err(|e| e.to_string())?;
        assert_eq!(
            l3_decision.fidelity_level,
            FidelityLevel::L3EngineeringCoupled
        );
        assert_eq!(
            l3_decision.recommended_backend,
            ComputeBackend::WorkstationCudaF64
        );
        assert!(
            l3_decision
                .allowed_interventions
                .iter()
                .any(|i| i == "prescribed_breach")
        );
        Ok(())
    }

    #[tokio::test]
    async fn basin_jobs_enforce_pre_body_auth_horizon_caps_and_reject_2d_interventions()
    -> Result<(), String> {
        use axum::http::Request;
        use tower::ServiceExt;

        let dir = tempfile::tempdir().map_err(|e| e.to_string())?;

        // 1. Hosted default (allow_async_jobs = false) returns 403 BEFORE body parse.
        let hosted_state = ApiState::open(dir.path())
            .map_err(|e| e.to_string())?
            .with_config(ServerConfig::hosted_default());
        let hosted_app = router(hosted_state);
        let auth_resp = hosted_app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/basin-jobs")
                    .header("content-type", "application/json")
                    .body(Body::from("not valid json {{{"))
                    .map_err(|e| e.to_string())?,
            )
            .await
            .map_err(|e| e.to_string())?;
        assert_eq!(auth_resp.status(), StatusCode::FORBIDDEN);

        // 2. Local mode rejects horizon_steps > 168 with 422.
        let local_state = ApiState::open(dir.path()).map_err(|e| e.to_string())?;
        let local_app = router(local_state);
        let spec = build_synthetic_river_network_spec(2)?;
        let over_horizon_body = serde_json::json!({
            "spec": spec,
            "horizon_steps": 169
        });
        let horizon_resp = local_app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/basin-jobs")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        serde_json::to_vec(&over_horizon_body).map_err(|e| e.to_string())?,
                    ))
                    .map_err(|e| e.to_string())?,
            )
            .await
            .map_err(|e| e.to_string())?;
        assert_eq!(horizon_resp.status(), StatusCode::UNPROCESSABLE_ENTITY);

        // 3. Rejects 2D bund/pond surface interventions with 422.
        let bad_2d_body = serde_json::json!({
            "spec": spec,
            "bunds": [{ "kind": "raise_levee", "delta_m": 1.5 }]
        });
        let int_resp = local_app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/basin-jobs")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        serde_json::to_vec(&bad_2d_body).map_err(|e| e.to_string())?,
                    ))
                    .map_err(|e| e.to_string())?,
            )
            .await
            .map_err(|e| e.to_string())?;
        assert_eq!(int_resp.status(), StatusCode::UNPROCESSABLE_ENTITY);
        let int_bytes = axum::body::to_bytes(int_resp.into_body(), 1024 * 64)
            .await
            .map_err(|e| e.to_string())?;
        let int_text = std::str::from_utf8(&int_bytes).map_err(|e| e.to_string())?;
        assert!(
            int_text.contains("2D surface interventions are not physically valid on 1D catchment routing"),
            "unexpected error body: {int_text}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn basin_jobs_post_get_and_delete_lifecycle_works() -> Result<(), String> {
        use crate::basin_jobs::BasinJobStatus;
        use axum::http::Request;
        use tower::ServiceExt;

        let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
        let state = ApiState::open(dir.path()).map_err(|e| e.to_string())?;
        let app = router(state.clone());

        // 1. Submit a 2-step job and poll GET until completed.
        let spec = build_synthetic_river_network_spec(2)?;
        let submit_body = serde_json::json!({
            "spec": spec,
            "storm_scale": 1.25,
            "horizon_steps": 2
        });
        let post_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/basin-jobs")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        serde_json::to_vec(&submit_body).map_err(|e| e.to_string())?,
                    ))
                    .map_err(|e| e.to_string())?,
            )
            .await
            .map_err(|e| e.to_string())?;
        assert_eq!(post_resp.status(), StatusCode::ACCEPTED);
        let post_bytes = axum::body::to_bytes(post_resp.into_body(), 1024 * 64)
            .await
            .map_err(|e| e.to_string())?;
        let created: BasinJobRecord =
            serde_json::from_slice(&post_bytes).map_err(|e| e.to_string())?;
        assert_eq!(created.status, BasinJobStatus::Queued);

        let mut latest = created.clone();
        for _ in 0..100 {
            let get_resp = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("GET")
                        .uri(format!("/api/v1/basin-jobs/{}", created.job_id))
                        .body(Body::empty())
                        .map_err(|e| e.to_string())?,
                )
                .await
                .map_err(|e| e.to_string())?;
            assert_eq!(get_resp.status(), StatusCode::OK);
            let get_bytes = axum::body::to_bytes(get_resp.into_body(), 1024 * 64)
                .await
                .map_err(|e| e.to_string())?;
            latest = serde_json::from_slice(&get_bytes).map_err(|e| e.to_string())?;
            if matches!(
                latest.status,
                BasinJobStatus::Completed | BasinJobStatus::Failed | BasinJobStatus::Cancelled
            ) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(
            latest.status,
            BasinJobStatus::Completed,
            "expected completed basin job, got: {latest:?}"
        );
        let summary = latest
            .summary
            .as_ref()
            .ok_or_else(|| "missing RiverNetworkReport summary".to_owned())?;
        assert!(summary.branch_count >= 1);
        assert!(summary.accepted_time_s > 0.0);

        // 2. Hold both semaphore permits so a new job stays queued, then DELETE it -> 200 cancelled.
        let p1 = Arc::clone(&state.river_network_semaphore)
            .acquire_owned()
            .await
            .map_err(|e| e.to_string())?;
        let p2 = Arc::clone(&state.river_network_semaphore)
            .acquire_owned()
            .await
            .map_err(|e| e.to_string())?;

        let post2_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/basin-jobs")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        serde_json::to_vec(&submit_body).map_err(|e| e.to_string())?,
                    ))
                    .map_err(|e| e.to_string())?,
            )
            .await
            .map_err(|e| e.to_string())?;
        assert_eq!(post2_resp.status(), StatusCode::ACCEPTED);
        let post2_bytes = axum::body::to_bytes(post2_resp.into_body(), 1024 * 64)
            .await
            .map_err(|e| e.to_string())?;
        let queued: BasinJobRecord =
            serde_json::from_slice(&post2_bytes).map_err(|e| e.to_string())?;
        assert_eq!(queued.status, BasinJobStatus::Queued);

        let del_resp = app
            .oneshot(
                Request::builder()
                    .method("DELETE")
                    .uri(format!("/api/v1/basin-jobs/{}", queued.job_id))
                    .body(Body::empty())
                    .map_err(|e| e.to_string())?,
            )
            .await
            .map_err(|e| e.to_string())?;
        assert_eq!(del_resp.status(), StatusCode::OK);
        let del_bytes = axum::body::to_bytes(del_resp.into_body(), 1024 * 64)
            .await
            .map_err(|e| e.to_string())?;
        let cancelled: BasinJobRecord =
            serde_json::from_slice(&del_bytes).map_err(|e| e.to_string())?;
        assert_eq!(cancelled.status, BasinJobStatus::Cancelled);

        drop(p1);
        drop(p2);
        Ok(())
    }

    #[tokio::test]
    async fn atlas_hydro_pmtiles_supports_head_range_416_and_byod_404() -> Result<(), String> {
        use axum::http::Request;
        use tower::ServiceExt;

        let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
        let state = ApiState::open(dir.path())
            .map_err(|e| e.to_string())?
            .with_context_dir(dir.path().to_path_buf());
        let app = router(state);

        // Missing file -> 404 (BYOD-safe).
        let r_missing = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/api/v1/atlas/hydro.pmtiles")
                    .body(Body::empty())
                    .map_err(|e| e.to_string())?,
            )
            .await
            .map_err(|e| e.to_string())?;
        assert_eq!(r_missing.status(), StatusCode::NOT_FOUND);

        let pm_dir = dir.path().join("river-atlas/compiled");
        std::fs::create_dir_all(&pm_dir).map_err(|e| e.to_string())?;
        let mut payload = b"PMTiles\x03".to_vec();
        payload.extend_from_slice(&vec![0_u8; 120]);
        std::fs::write(pm_dir.join("hydro.pmtiles"), &payload).map_err(|e| e.to_string())?;

        // HEAD -> 200 with Accept-Ranges and Content-Length.
        let r_head = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("HEAD")
                    .uri("/api/v1/atlas/hydro.pmtiles")
                    .body(Body::empty())
                    .map_err(|e| e.to_string())?,
            )
            .await
            .map_err(|e| e.to_string())?;
        assert_eq!(r_head.status(), StatusCode::OK);
        assert_eq!(r_head.headers().get(header::ACCEPT_RANGES).unwrap(), "bytes");
        assert_eq!(
            r_head.headers().get(header::CONTENT_LENGTH).unwrap(),
            &payload.len().to_string()
        );

        // Range: bytes=0-6 -> 206 Partial Content with "PMTiles" magic.
        let r_206 = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/api/v1/atlas/hydro.pmtiles")
                    .header(header::RANGE, "bytes=0-6")
                    .body(Body::empty())
                    .map_err(|e| e.to_string())?,
            )
            .await
            .map_err(|e| e.to_string())?;
        assert_eq!(r_206.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(
            r_206.headers().get(header::CONTENT_RANGE).unwrap(),
            &format!("bytes 0-6/{}", payload.len())
        );
        let body = axum::body::to_bytes(r_206.into_body(), 1024)
            .await
            .map_err(|e| e.to_string())?;
        assert_eq!(&body[..], b"PMTiles");

        // Invalid range -> 416 Range Not Satisfiable.
        let r_416 = app
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/api/v1/atlas/hydro.pmtiles")
                    .header(header::RANGE, "bytes=9999-10000")
                    .body(Body::empty())
                    .map_err(|e| e.to_string())?,
            )
            .await
            .map_err(|e| e.to_string())?;
        assert_eq!(r_416.status(), StatusCode::RANGE_NOT_SATISFIABLE);

        // Corrupt PMTiles v3 header check lives in atlas_catchments_pmtiles_supports_head_range_416_and_byod_404.
        Ok(())
    }

    #[tokio::test]
    async fn atlas_catchments_pmtiles_supports_head_range_416_and_byod_404() -> Result<(), String> {
        use axum::{body::to_bytes, http::Request};
        use tower::ServiceExt;

        let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
        let state = ApiState::open(dir.path())
            .map_err(|e| e.to_string())?
            .with_context_dir(dir.path().to_path_buf());
        let app = router(state);

        // Missing file -> 404 (BYOD-safe).
        let r_404 = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/api/v1/atlas/catchments.pmtiles")
                    .body(Body::empty())
                    .map_err(|e| e.to_string())?,
            )
            .await
            .map_err(|e| e.to_string())?;
        assert_eq!(r_404.status(), StatusCode::NOT_FOUND);

        let pm_dir = dir.path().join("river-atlas/compiled");
        std::fs::create_dir_all(&pm_dir).map_err(|e| e.to_string())?;
        let mut payload = b"PMTiles\x03".to_vec();
        payload.extend_from_slice(&vec![0x5Au8; 128]);
        std::fs::write(pm_dir.join("catchments.pmtiles"), &payload).map_err(|e| e.to_string())?;

        let r_head = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("HEAD")
                    .uri("/api/v1/atlas/catchments.pmtiles")
                    .body(Body::empty())
                    .map_err(|e| e.to_string())?,
            )
            .await
            .map_err(|e| e.to_string())?;
        assert_eq!(r_head.status(), StatusCode::OK);
        assert_eq!(r_head.headers().get(header::ACCEPT_RANGES).unwrap(), "bytes");
        assert_eq!(
            r_head.headers().get(header::CONTENT_LENGTH).unwrap(),
            &payload.len().to_string()
        );

        let r_206 = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/api/v1/atlas/catchments.pmtiles")
                    .header(header::RANGE, "bytes=0-6")
                    .body(Body::empty())
                    .map_err(|e| e.to_string())?,
            )
            .await
            .map_err(|e| e.to_string())?;
        assert_eq!(r_206.status(), StatusCode::PARTIAL_CONTENT);
        let body = to_bytes(r_206.into_body(), 1024)
            .await
            .map_err(|e| e.to_string())?;
        assert_eq!(&body[..], b"PMTiles");

        let r_416 = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/api/v1/atlas/catchments.pmtiles")
                    .header(header::RANGE, "bytes=9999-10000")
                    .body(Body::empty())
                    .map_err(|e| e.to_string())?,
            )
            .await
            .map_err(|e| e.to_string())?;
        assert_eq!(r_416.status(), StatusCode::RANGE_NOT_SATISFIABLE);

        // Corrupt PMTiles v3 header must return HTTP 503 (never serve corrupt bytes).
        std::fs::write(pm_dir.join("catchments.pmtiles"), b"BADDATA_NOT_PMTILES")
            .map_err(|e| e.to_string())?;
        let r_503 = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/api/v1/atlas/catchments.pmtiles")
                    .header(header::RANGE, "bytes=0-6")
                    .body(Body::empty())
                    .map_err(|e| e.to_string())?,
            )
            .await
            .map_err(|e| e.to_string())?;
        assert_eq!(r_503.status(), StatusCode::SERVICE_UNAVAILABLE);

        // Allowlisted diagnostic archive name returns 404 when absent; unknown name returns 404.
        let r_diag = app
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/api/v1/atlas/tiles/coastal-terminal-audit.pmtiles")
                    .body(Body::empty())
                    .map_err(|e| e.to_string())?,
            )
            .await
            .map_err(|e| e.to_string())?;
        assert_eq!(r_diag.status(), StatusCode::NOT_FOUND);

        Ok(())
    }

    #[tokio::test]
    async fn engineering_dashboard_and_terrain_uncertainty_pmtiles_routes() -> Result<(), String> {
        use axum::{body::to_bytes, http::Request};
        use tower::ServiceExt;

        let tmp = tempfile::tempdir().map_err(|e| e.to_string())?;
        let state = ApiState::open(tmp.path())
            .map_err(|e| e.to_string())?
            .with_context_dir(tmp.path().to_path_buf());
        let app_empty = router(state.clone());
        let r_404 = app_empty
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/api/river-atlas/engineering-dashboard")
                    .body(Body::empty())
                    .map_err(|e| e.to_string())?,
            )
            .await
            .map_err(|e| e.to_string())?;
        assert_eq!(r_404.status(), StatusCode::NOT_FOUND);

        let rel = tmp.path().join("river-atlas/releases/rel-a");
        let tiles = rel.join("tiles");
        std::fs::create_dir_all(&tiles).map_err(|e| e.to_string())?;
        std::fs::write(
            rel.join("manifest.json"),
            r#"{"schema_version":"arus.atlas_release_manifest.v1","release_id":"rel-a","artifacts":{}}"#,
        )
        .map_err(|e| e.to_string())?;
        std::fs::write(
            rel.join("engineering_dashboard.json"),
            r#"{"release_id":"rel-a","status":"ok"}"#,
        )
        .map_err(|e| e.to_string())?;
        let mut pmtiles_buf = vec![0u8; 127];
        pmtiles_buf[..8].copy_from_slice(b"PMTiles\x03");
        std::fs::write(tiles.join("terrain-routing-uncertainty.pmtiles"), &pmtiles_buf)
            .map_err(|e| e.to_string())?;
        #[cfg(unix)]
        std::os::unix::fs::symlink(&rel, tmp.path().join("river-atlas/current"))
            .map_err(|e| e.to_string())?;

        let r_dash = router(state.clone())
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/api/river-atlas/engineering-dashboard")
                    .body(Body::empty())
                    .map_err(|e| e.to_string())?,
            )
            .await
            .map_err(|e| e.to_string())?;
        assert_eq!(r_dash.status(), StatusCode::OK);
        let body = to_bytes(r_dash.into_body(), usize::MAX)
            .await
            .map_err(|e| e.to_string())?;
        let parsed: serde_json::Value =
            serde_json::from_slice(&body).map_err(|e| e.to_string())?;
        assert_eq!(parsed["release_id"], "rel-a");

        let r_ok = router(state.clone())
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/api/v1/atlas/tiles/terrain-routing-uncertainty.pmtiles")
                    .body(Body::empty())
                    .map_err(|e| e.to_string())?,
            )
            .await
            .map_err(|e| e.to_string())?;
        assert_eq!(r_ok.status(), StatusCode::OK);

        std::fs::write(tiles.join("terrain-routing-uncertainty.pmtiles"), b"not-pmtiles")
            .map_err(|e| e.to_string())?;
        let r_bad = router(state.clone())
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/api/v1/atlas/tiles/terrain-routing-uncertainty.pmtiles")
                    .body(Body::empty())
                    .map_err(|e| e.to_string())?,
            )
            .await
            .map_err(|e| e.to_string())?;
        assert_eq!(r_bad.status(), StatusCode::SERVICE_UNAVAILABLE);

        let new_archives = [
            "routing-direction-uncertainty.pmtiles",
            "routing-destination-uncertainty.pmtiles",
            "gauge-upstream-coverage.pmtiles",
            "hydraulic-instability.pmtiles",
            "assimilation-innovation.pmtiles",
            "assimilation-storage.pmtiles",
            "forecast-skill.pmtiles",
        ];
        for name in new_archives {
            let r_missing = router(state.clone())
                .oneshot(
                    Request::builder()
                        .method("GET")
                        .uri(format!("/api/v1/atlas/tiles/{name}"))
                        .body(Body::empty())
                        .map_err(|e| e.to_string())?,
                )
                .await
                .map_err(|e| e.to_string())?;
            assert_eq!(r_missing.status(), StatusCode::NOT_FOUND, "{name} missing");
            std::fs::write(tiles.join(name), &pmtiles_buf).map_err(|e| e.to_string())?;
            let r_valid = router(state.clone())
                .oneshot(
                    Request::builder()
                        .method("GET")
                        .uri(format!("/api/v1/atlas/tiles/{name}"))
                        .body(Body::empty())
                        .map_err(|e| e.to_string())?,
                )
                .await
                .map_err(|e| e.to_string())?;
            assert_eq!(r_valid.status(), StatusCode::OK, "{name} valid");
            std::fs::write(tiles.join(name), b"corrupt-pmtiles").map_err(|e| e.to_string())?;
            let r_corrupt = router(state.clone())
                .oneshot(
                    Request::builder()
                        .method("GET")
                        .uri(format!("/api/v1/atlas/tiles/{name}"))
                        .body(Body::empty())
                        .map_err(|e| e.to_string())?,
                )
                .await
                .map_err(|e| e.to_string())?;
            assert_eq!(
                r_corrupt.status(),
                StatusCode::SERVICE_UNAVAILABLE,
                "{name} corrupt"
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn atlas_query_multi_segment_unresolved_chainage_never_falls_back() -> Result<(), String> {
        use axum::{body::to_bytes, http::Request};
        use tower::ServiceExt;

        let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
        let atlas_dir = dir.path().join("river-atlas/compiled");
        std::fs::create_dir_all(&atlas_dir).map_err(|e| e.to_string())?;
        // Corridor WITHOUT matching centerline -> chainage_m is null.
        let geojson = serde_json::json!({
            "type": "FeatureCollection",
            "features": [{
                "type": "Feature",
                "properties": {
                    "kind": "corridor",
                    "reach_id": 77,
                    "river_id": "river:1:alpha",
                    "river_name": "Alpha River",
                    "width_m": 120.0
                },
                "geometry": {
                    "type": "Polygon",
                    "coordinates": [[
                        [10.0, 1.0], [10.1, 1.0], [10.1, 1.1], [10.0, 1.1], [10.0, 1.0]
                    ]]
                }
            }]
        });
        std::fs::write(
            atlas_dir.join("hydro-corridors.geojson"),
            serde_json::to_string(&geojson).map_err(|e| e.to_string())?,
        )
        .map_err(|e| e.to_string())?;

        // Two segments sharing parent atlas:77 without chainage_start/end.
        let bfg = serde_json::json!({
            "schema_version": "basin-flow-graph.v3",
            "generated_utc": "2026-12-31T00:00:00Z",
            "legacy_compat": true,
            "dem_source": "synthetic",
            "dem_resolution_m": 30,
            "coverage_bbox": { "south": 0.0, "west": 9.0, "north": 2.0, "east": 11.0 },
            "tile_deg": 0.05,
            "basins": [{
                "basin_id": "b1",
                "name": "Alpha",
                "outlet_lat": 1.0,
                "outlet_lon": 10.1,
                "area_km2": 100.0,
                "bbox": [9.0, 0.0, 11.0, 2.0]
            }],
            "reaches": [
                {
                    "reach_id": "atlas:77#0", "basin_id": "b1", "name": "Alpha",
                    "strahler_order": 3, "downstream_reach_id": "atlas:77#1",
                    "dem_d8_distance_km": 1.0, "head_elev_m": 20.0, "tail_elev_m": 10.0,
                    "mean_slope": 0.01, "local_area_km2": 50.0, "upstream_area_km2": 50.0,
                    "regulated_by_dam": false, "tidal_backwater_zone": false,
                    "rain_sample_points": []
                },
                {
                    "reach_id": "atlas:77#1", "basin_id": "b1", "name": "Alpha",
                    "strahler_order": 3, "downstream_reach_id": null,
                    "dem_d8_distance_km": 1.0, "head_elev_m": 10.0, "tail_elev_m": 1.0,
                    "mean_slope": 0.009, "local_area_km2": 50.0, "upstream_area_km2": 100.0,
                    "regulated_by_dam": false, "tidal_backwater_zone": false,
                    "rain_sample_points": []
                }
            ],
            "tile_index": {}
        });
        std::fs::write(
            dir.path().join("basin-flow-graph.v3.json"),
            serde_json::to_string(&bfg).map_err(|e| e.to_string())?,
        )
        .map_err(|e| e.to_string())?;

        let state = ApiState::open(dir.path())
            .map_err(|e| e.to_string())?
            .with_context_dir(dir.path().to_path_buf());
        let app = router(state);
        let resp = app
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/api/v1/atlas/query?lat=1.05&lon=10.05")
                    .body(Body::empty())
                    .map_err(|e| e.to_string())?,
            )
            .await
            .map_err(|e| e.to_string())?;
        assert_eq!(resp.status(), StatusCode::OK);
        let body = to_bytes(resp.into_body(), 64 * 1024)
            .await
            .map_err(|e| e.to_string())?;
        let val: serde_json::Value =
            serde_json::from_slice(&body).map_err(|e| e.to_string())?;
        assert_eq!(val["found"], true);
        assert_eq!(val["atlas_reach_id"], 77);
        assert!(val["segment_id"].is_null());
        assert_eq!(val["segment_resolution_status"], "unresolved_chainage");
        Ok(())
    }

    #[tokio::test]
    async fn atlas_query_prefers_atlas_query_index_over_hydro_corridors() -> Result<(), String> {
        use axum::{body::to_bytes, http::Request};
        use tower::ServiceExt;

        let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
        let atlas_dir = dir.path().join("river-atlas/compiled");
        std::fs::create_dir_all(&atlas_dir).map_err(|e| e.to_string())?;
        // Display corridors omits reach 1671.
        let display_gj = serde_json::json!({ "type": "FeatureCollection", "features": [] });
        std::fs::write(
            atlas_dir.join("hydro-corridors.geojson"),
            serde_json::to_string(&display_gj).map_err(|e| e.to_string())?,
        )
        .map_err(|e| e.to_string())?;
        // Full server-side query index includes reach 1671 centerline.
        let query_gj = serde_json::json!({
            "type": "FeatureCollection",
            "features": [{
                "type": "Feature",
                "properties": {
                    "feature_type": "centerline",
                    "reach_id": 1671,
                    "river_id": "river:37:alpha-1671",
                    "river_name": "Alpha Reach 1671",
                    "width_m": 13.8
                },
                "geometry": {
                    "type": "LineString",
                    "coordinates": [[100.6340, 4.60485], [100.6350, 4.60485]]
                }
            }]
        });
        std::fs::write(
            atlas_dir.join("atlas-query-index.geojson"),
            serde_json::to_string(&query_gj).map_err(|e| e.to_string())?,
        )
        .map_err(|e| e.to_string())?;

        let state = ApiState::open(dir.path())
            .map_err(|e| e.to_string())?
            .with_context_dir(dir.path().to_path_buf());
        let app = router(state);
        let resp = app
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/api/v1/atlas/query?lat=4.60485&lon=100.63451")
                    .body(Body::empty())
                    .map_err(|e| e.to_string())?,
            )
            .await
            .map_err(|e| e.to_string())?;
        assert_eq!(resp.status(), StatusCode::OK);
        let body = to_bytes(resp.into_body(), 64 * 1024)
            .await
            .map_err(|e| e.to_string())?;
        let val: serde_json::Value =
            serde_json::from_slice(&body).map_err(|e| e.to_string())?;
        assert_eq!(val["found"], true);
        assert_eq!(val["reach_id"], 1671);
        Ok(())
    }

    #[test]
    fn immutable_release_rejects_corrupt_hash_and_falls_back_cleanly() -> Result<(), String> {
        let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
        let manifest_loaded = AtlasTerrainManifestCache::default();
        assert!(manifest_loaded.load(dir.path()).is_none());

        // Write immutable release with corrupt digest -> integrity_ok == false.
        let rel_dir = dir.path().join("river-atlas/current");
        let graph_dir = rel_dir.join("graph");
        std::fs::create_dir_all(&graph_dir).map_err(|e| e.to_string())?;
        let data = b"{\"hello\":\"world\"}";
        std::fs::write(graph_dir.join("bfg.json"), data).map_err(|e| e.to_string())?;
        let (good_hex, good_len) = sha256_hex_file(&graph_dir.join("bfg.json")).unwrap();
        let bad_manifest = serde_json::json!({
            "schema_version": "arus.atlas_release_manifest.v1",
            "release_id": "rel-001",
            "manifest_sha256": "deadbeef",
            "graph_revision": "g1",
            "terrain_revision": "t1",
            "atlas_revision": "a1",
            "artifacts": {
                "bfg": { "sha256": "0000000000000000", "bytes": good_len, "path": "graph/bfg.json" }
            }
        });
        std::fs::write(
            rel_dir.join("manifest.json"),
            serde_json::to_string(&bad_manifest).unwrap(),
        )
        .map_err(|e| e.to_string())?;
        let loaded_bad = manifest_loaded.load(dir.path()).expect("manifest loaded");
        assert!(!loaded_bad.data.integrity_ok);
        assert!(loaded_bad.data.degraded_reason.is_some());

        // Missing file inside active release must NOT fall back to flat file.
        std::fs::write(dir.path().join("basin-flow-graph.v3.json"), data)
            .map_err(|e| e.to_string())?;
        assert!(
            resolve_release_or_flat(
                dir.path(),
                "graph/basin-flow-graph.v3.json",
                "basin-flow-graph.v3.json"
            )
            .is_none()
        );

        // Fix digest on 1-artifact manifest -> still rejected because mandatory inventory keys are missing.
        let one_art_manifest = serde_json::json!({
            "schema_version": "arus.atlas_release_manifest.v1",
            "release_id": "rel-001",
            "manifest_sha256": good_hex,
            "graph_revision": "g1",
            "terrain_revision": "t1",
            "atlas_revision": "a1",
            "artifacts": {
                "bfg_v3": { "sha256": good_hex, "bytes": good_len, "path": "graph/bfg.json" }
            }
        });
        std::fs::write(
            rel_dir.join("manifest.json"),
            serde_json::to_string(&one_art_manifest).unwrap(),
        )
        .map_err(|e| e.to_string())?;
        let manifest_cache_one = AtlasTerrainManifestCache::default();
        let loaded_one = manifest_cache_one.load(dir.path()).expect("manifest one");
        assert!(!loaded_one.data.integrity_ok);
        assert!(
            loaded_one
                .data
                .degraded_reason
                .as_deref()
                .unwrap_or("")
                .contains("missing mandatory")
        );

        // All 6 mandatory keys with valid digests -> integrity_ok == true.
        let mut arts = serde_json::Map::new();
        for &key in MANDATORY_RELEASE_ARTIFACTS {
            arts.insert(
                key.to_owned(),
                serde_json::json!({
                    "sha256": good_hex,
                    "bytes": good_len,
                    "path": "graph/bfg.json"
                }),
            );
        }
        let good_manifest = serde_json::json!({
            "schema_version": "arus.atlas_release_manifest.v1",
            "release_id": "rel-001",
            "manifest_sha256": good_hex,
            "graph_revision": "g1",
            "terrain_revision": "t1",
            "atlas_revision": "a1",
            "artifacts": arts
        });
        std::fs::write(
            rel_dir.join("manifest.json"),
            serde_json::to_string(&good_manifest).unwrap(),
        )
        .map_err(|e| e.to_string())?;
        let manifest_cache_ok = AtlasTerrainManifestCache::default();
        let loaded_ok = manifest_cache_ok.load(dir.path()).expect("manifest ok");
        assert!(loaded_ok.data.integrity_ok);
        assert!(loaded_ok.data.degraded_reason.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn atlas_drainage_resolves_hillside_coordinate_outside_corridor() -> Result<(), String> {
        use axum::{body::to_bytes, http::Request};
        use tower::ServiceExt;

        let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
        let tdir = dir.path().join("river-atlas/compiled");
        std::fs::create_dir_all(&tdir).map_err(|e| e.to_string())?;
        let own_idx = serde_json::json!({
            "schema_version": "arus.terrain_ownership_index.v1",
            "release_id": "rel-test",
            "terrain_revision": "t1",
            "domains": [{
                "domain_id": "dom-a",
                "bounds_wgs84": [10.0, 1.0, 11.0, 2.0],
                "cols": 2,
                "rows": 2,
                "row_order": "north_to_south",
                "terrain_resolution_m": 120,
                "ownership_method": "fabdem_d8",
                "nodata_value": -1,
                "codes": [1, 1, 2, -1],
                "reach_lookup": [
                    {
                        "code": 1,
                        "drainage_basin": "basin-north",
                        "receiving_reach": "atlas:10#0",
                        "downstream_destination": "ocean",
                        "runoff_destination_kind": "hydraulic_cell",
                        "provenance": "fabdem_d8",
                        "confidence_uncalibrated": 0.95
                    },
                    {
                        "code": 2,
                        "drainage_basin": "basin-south",
                        "receiving_reach": "atlas:20#0",
                        "downstream_destination": "ocean",
                        "runoff_destination_kind": "reduced_tributary",
                        "provenance": "fabdem_d8",
                        "confidence_uncalibrated": 0.9
                    }
                ]
            }]
        });
        std::fs::write(
            tdir.join("terrain-ownership-index.json"),
            serde_json::to_string(&own_idx).unwrap(),
        )
        .map_err(|e| e.to_string())?;

        let state = ApiState::open(dir.path())
            .map_err(|e| e.to_string())?
            .with_context_dir(dir.path().to_path_buf());
        let app = router(state);
        let resp = app
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/api/v1/atlas/drainage?lat=1.75&lon=10.25")
                    .body(Body::empty())
                    .map_err(|e| e.to_string())?,
            )
            .await
            .map_err(|e| e.to_string())?;
        assert_eq!(resp.status(), StatusCode::OK);
        let body = to_bytes(resp.into_body(), 64 * 1024)
            .await
            .map_err(|e| e.to_string())?;
        let val: serde_json::Value = serde_json::from_slice(&body).map_err(|e| e.to_string())?;
        assert_eq!(val["status"], "ok");
        assert_eq!(val["resolution_sufficient"], true);
        assert_eq!(val["found"], true);
        assert_eq!(val["in_river_corridor"], false);
        assert_eq!(val["drainage_basin"], "basin-north");
        assert_eq!(val["receiving_reach"], "atlas:10#0");
        assert_eq!(val["release_id"], "rel-test");

        // Nodata pixel -> explicit unknown status.
        let resp_nd = router(
            ApiState::open(dir.path())
                .map_err(|e| e.to_string())?
                .with_context_dir(dir.path().to_path_buf()),
        )
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/api/v1/atlas/drainage?lat=1.25&lon=10.75")
                .body(Body::empty())
                .map_err(|e| e.to_string())?,
        )
        .await
        .map_err(|e| e.to_string())?;
        assert_eq!(resp_nd.status(), StatusCode::OK);
        let nd_val: serde_json::Value =
            serde_json::from_slice(&to_bytes(resp_nd.into_body(), 64 * 1024).await.map_err(|e| e.to_string())?)
                .map_err(|e| e.to_string())?;
        assert_eq!(nd_val["status"], "unknown");
        assert_eq!(nd_val["resolution_sufficient"], false);
        assert_eq!(nd_val["found"], false);
        assert!(nd_val["drainage_basin"].is_null());

        // Coarse/voronoi fallback ownership_method -> explicit unknown status.
        let mut fallback_idx = own_idx.clone();
        fallback_idx["domains"][0]["ownership_method"] = serde_json::json!("voronoi_fallback");
        std::fs::write(
            tdir.join("terrain-ownership-index.json"),
            serde_json::to_string(&fallback_idx).unwrap(),
        )
        .map_err(|e| e.to_string())?;
        let resp_fb = router(
            ApiState::open(dir.path())
                .map_err(|e| e.to_string())?
                .with_context_dir(dir.path().to_path_buf()),
        )
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/api/v1/atlas/drainage?lat=1.75&lon=10.25")
                .body(Body::empty())
                .map_err(|e| e.to_string())?,
        )
        .await
        .map_err(|e| e.to_string())?;
        assert_eq!(resp_fb.status(), StatusCode::OK);
        let fb_val: serde_json::Value =
            serde_json::from_slice(&to_bytes(resp_fb.into_body(), 64 * 1024).await.map_err(|e| e.to_string())?)
                .map_err(|e| e.to_string())?;
        assert_eq!(fb_val["status"], "unknown");
        assert_eq!(fb_val["resolution_sufficient"], false);
        assert_eq!(fb_val["found"], false);
        assert!(fb_val["drainage_basin"].is_null());

        // Adaptive 30 m fine patch resolves a coordinate inside a coarse nodata/uncertain cell.
        let mut patched_idx = own_idx.clone();
        patched_idx["fine_patches"] = serde_json::json!([{
            "domain_id": "dom-a-divide-30m",
            "bounds_wgs84": [10.5, 1.0, 11.0, 1.5],
            "cols": 2,
            "rows": 2,
            "row_order": "north_to_south",
            "terrain_resolution_m": 30.0,
            "ownership_method": "fabdem_d8_30m_patch",
            "nodata_value": -1,
            "codes": [2, 2, 2, 2],
            "reach_lookup": [
                {
                    "code": 2,
                    "drainage_basin": "basin-south",
                    "receiving_reach": "atlas:20#0",
                    "downstream_destination": "ocean",
                    "runoff_destination_kind": "reduced_tributary",
                    "provenance": "fabdem_d8_30m_patch",
                    "confidence_uncalibrated": 0.98
                }
            ]
        }]);
        std::fs::write(
            tdir.join("terrain-ownership-index.json"),
            serde_json::to_string(&patched_idx).unwrap(),
        )
        .map_err(|e| e.to_string())?;
        let resp_patch = router(
            ApiState::open(dir.path())
                .map_err(|e| e.to_string())?
                .with_context_dir(dir.path().to_path_buf()),
        )
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/api/v1/atlas/drainage?lat=1.25&lon=10.75")
                .body(Body::empty())
                .map_err(|e| e.to_string())?,
        )
        .await
        .map_err(|e| e.to_string())?;
        assert_eq!(resp_patch.status(), StatusCode::OK);
        let p_val: serde_json::Value = serde_json::from_slice(
            &to_bytes(resp_patch.into_body(), 64 * 1024)
                .await
                .map_err(|e| e.to_string())?,
        )
        .map_err(|e| e.to_string())?;
        assert_eq!(p_val["status"], "ok");
        assert_eq!(p_val["resolution_sufficient"], true);
        assert_eq!(p_val["terrain_resolution_m"], 30.0);
        assert_eq!(p_val["ownership_method"], "fabdem_d8_30m_patch");
        assert_eq!(p_val["drainage_basin"], "basin-south");
        assert_eq!(p_val["receiving_reach"], "atlas:20#0");

        // Overlapping fine patches with reversed order yield bit-identical response and flag conflict.
        let patch_a = serde_json::json!({
            "domain_id": "patch-a",
            "bounds_wgs84": [10.4, 1.0, 11.0, 1.6],
            "cols": 2,
            "rows": 2,
            "row_order": "north_to_south",
            "terrain_resolution_m": 30.0,
            "ownership_method": "fabdem_d8_30m_patch",
            "nodata_value": -1,
            "codes": [1, 1, 1, 1],
            "reach_lookup": [{ "code": 1, "drainage_basin": "basin-north", "receiving_reach": "atlas:10#0" }]
        });
        let patch_b = serde_json::json!({
            "domain_id": "patch-b",
            "bounds_wgs84": [10.5, 1.0, 11.0, 1.5],
            "cols": 2,
            "rows": 2,
            "row_order": "north_to_south",
            "terrain_resolution_m": 30.0,
            "ownership_method": "fabdem_d8_30m_patch",
            "nodata_value": -1,
            "codes": [2, 2, 2, 2],
            "reach_lookup": [{ "code": 2, "drainage_basin": "basin-south", "receiving_reach": "atlas:20#0" }]
        });
        let query_order = |patches: Vec<serde_json::Value>| {
            let mut idx = own_idx.clone();
            idx["fine_patches"] = serde_json::json!(patches);
            std::fs::write(
                tdir.join("terrain-ownership-index.json"),
                serde_json::to_string(&idx).unwrap(),
            )
            .unwrap();
        };
        query_order(vec![patch_a.clone(), patch_b.clone()]);
        let r1 = router(
            ApiState::open(dir.path()).unwrap().with_context_dir(dir.path().to_path_buf()),
        )
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/api/v1/atlas/drainage?lat=1.25&lon=10.75")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
        let v1: serde_json::Value =
            serde_json::from_slice(&to_bytes(r1.into_body(), 64 * 1024).await.unwrap()).unwrap();
        query_order(vec![patch_b, patch_a]);
        let r2 = router(
            ApiState::open(dir.path()).unwrap().with_context_dir(dir.path().to_path_buf()),
        )
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/api/v1/atlas/drainage?lat=1.25&lon=10.75")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
        let v2: serde_json::Value =
            serde_json::from_slice(&to_bytes(r2.into_body(), 64 * 1024).await.unwrap()).unwrap();
        assert_eq!(v1, v2);
        assert_eq!(v1["patch_conflict"], true);
        Ok(())
    }

    #[test]
    fn overlapping_corridor_selection_is_order_invariant() -> Result<(), String> {
        let f_a_poly = serde_json::json!({
            "type": "Feature",
            "properties": {
                "feature_type": "corridor", "reach_id": 10, "river_id": "r:a",
                "river_name": "River A", "width_m": 100.0, "provenance": "prior"
            },
            "geometry": { "type": "Polygon", "coordinates": [[
                [10.0, 1.0], [10.1, 1.0], [10.1, 1.1], [10.0, 1.1], [10.0, 1.0]
            ]]}
        });
        let f_a_line = serde_json::json!({
            "type": "Feature",
            "properties": {
                "feature_type": "centerline", "reach_id": 10, "river_id": "r:a",
                "river_name": "River A", "width_m": 100.0, "provenance": "prior"
            },
            "geometry": { "type": "LineString", "coordinates": [[10.0, 1.04], [10.1, 1.04]] }
        });
        let f_b_poly = serde_json::json!({
            "type": "Feature",
            "properties": {
                "feature_type": "corridor", "reach_id": 20, "river_id": "r:b",
                "river_name": "River B", "width_m": 150.0, "provenance": "measured"
            },
            "geometry": { "type": "Polygon", "coordinates": [[
                [10.0, 1.0], [10.1, 1.0], [10.1, 1.1], [10.0, 1.1], [10.0, 1.0]
            ]]}
        });
        let f_b_line = serde_json::json!({
            "type": "Feature",
            "properties": {
                "feature_type": "centerline", "reach_id": 20, "river_id": "r:b",
                "river_name": "River B", "width_m": 150.0, "provenance": "measured"
            },
            "geometry": { "type": "LineString", "coordinates": [[10.0, 1.05], [10.1, 1.05]] }
        });

        let orders = [
            vec![&f_a_poly, &f_a_line, &f_b_poly, &f_b_line],
            vec![&f_b_poly, &f_b_line, &f_a_poly, &f_a_line],
            vec![&f_b_line, &f_a_poly, &f_b_poly, &f_a_line],
            vec![&f_a_line, &f_b_line, &f_b_poly, &f_a_poly],
        ];
        let mut results = Vec::new();
        for ord in orders {
            let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
            let p = dir.path().join("idx.geojson");
            let gj = serde_json::json!({ "type": "FeatureCollection", "features": ord });
            std::fs::write(&p, serde_json::to_string(&gj).map_err(|e| e.to_string())?)
                .map_err(|e| e.to_string())?;
            let meta = std::fs::metadata(&p).map_err(|e| e.to_string())?;
            let idx = build_atlas_hydro_index(p, meta.modified().unwrap(), meta.len()).unwrap();
            let q = query_atlas_index(&idx, 1.049, 10.05);
            results.push((q["reach_id"].clone(), q["distance_m"].clone()));
        }
        // Closer centerline (reach 20 at 1.05) wins regardless of feature order.
        for r in &results {
            assert_eq!(r.0, 20);
            assert_eq!(r.1, results[0].1);
        }
        Ok(())
    }
}
