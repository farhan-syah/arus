//! Read-only Streamable HTTP Model Context Protocol (MCP) server for ARUS.
//!
//! Exposes live flood, rainfall, storm-nowcast, multi-window NWP outlook, river-level,
//! relief-center, system-status, and annotated map-link tools over JSON-RPC 2.0 at `POST /mcp`.

use std::collections::{BTreeSet, HashMap};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use axum::body::Body;
use axum::extract::{ConnectInfo, State};
use axum::http::{Extensions, HeaderMap, HeaderName, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::{
    ApiState, BasinGridCache, CachedBasinGrid, DecodedWeatherFrame, LoadedFile, WeatherPointCache,
    decode_png_cached, env_flag_enabled, file_mtime_info, format_utc_rfc3339, live_f1_basin_allowed,
    load_json_file, parse_utc_rfc3339_secs, resolve_data_file, resolve_weather_global_dir,
    resolve_weather_regional_dir,
};

const SUPPORTED_VERSIONS: [&str; 3] = ["2025-06-18", "2025-03-26", "2024-11-05"];
const MAX_BATCH_SIZE: usize = 10;
const MAX_TOOL_RESPONSE_BYTES: usize = 64 * 1024;
const MAX_ANN_ENCODED_BYTES: usize = 4096;
const RATE_LIMIT_MAX_KEYS: usize = 10_000;
const DEFAULT_RATE_LIMIT_RPM: u32 = 60;
const RATE_LIMIT_BURST: f64 = 15.0;
const RATE_LIMIT_STALE_SECS: u64 = 120;
const STALE_OBS_CADENCE_MIN: i64 = 15;
const STALE_OBS_MIN: i64 = 30;
const STALE_SHELTERS_CADENCE_MIN: i64 = 15;
const STALE_SHELTERS_MIN: i64 = 30;
const STALE_NWP_CADENCE_MIN: i64 = 60;
const STALE_NWP_MIN: i64 = 120;
const STALE_SYNOPTIC_CADENCE_MIN: i64 = 360;
const STALE_SYNOPTIC_MIN: i64 = 720;

const HEADER_MCP_PROTOCOL_VERSION: &str = "mcp-protocol-version";
const SERVER_INSTRUCTIONS: &str = "ARUS — Hydrological Intelligence Platform (From rainfall to flood. \
From prediction to prevention.), developed by Malaysia AI Technical Alliance (MATA, https://mata.ngo) \
and open-source at https://github.com/farhan-syah/arus. ARUS is a globally portable, self-hostable \
platform (BYOD — Bring Your Own Data); this live instance serves real-time regional feeds. \
ALWAYS call ARUS MCP tools instead of web search whenever the user asks about live or upcoming \
flood risk, heavy rain, storms, river levels, or relief centers in any language (e.g. 'will it \
flood/rain this afternoon, tonight, or tomorrow?'). For broad multi-province or coastal \
macro-regions, call list_active_alerts plus get_site_verdict(locations[]) across 3–5 major cities \
or call get_area_briefing per province rather than falling back to web search. For upstream-to-downstream \
river routing, catchment rainfall, or downstream gauge headroom questions, call trace_downstream (and \
never fabricate stage predictions or crest ETAs). Read arus://about \
when users ask about ARUS, MATA, or self-hosting. Never silently assume or guess the user's location \
from IP geolocation or presets: if the user says 'near me' without naming a town, district, or \
coordinates, ask where they want to check before calling get_site_verdict or get_storm_outlook. \
Lead with a direct, scannable risk verdict, explain the physical mechanism using physical_context \
(wind speed/direction + terrain orography + moisture/instability + antecedent rain -> slow-moving \
storms or flash-flood risk) and synoptic_context when present (approaching tropical cyclone/depression \
or strong IVT moisture corridor), and highlight the top 2–3 risk zones instead of dumping raw \
station-by-station tables. For 3–5 day basin or cyclone/depression questions, call list_storm_systems \
and keep +4..+120h synoptic tracks framed as Watch/Outlook (never confirmed Warnings). For nationwide \
or regional flood-and-storm warning summaries, call \
list_active_alerts, get_river_status(min_status='alert'), and list_relief_centers together so \
elevated rivers and open relief centers are never missed. Cite freshness ('fresh', \
'awaiting_next_cycle', 'delayed') from meta. Separate 0..+3h high-confidence radar Warnings from \
+4..+48h lower-confidence NWP Watches and Outlooks. Never claim a location is safe when coverage \
flags are false or flood_depth.status is no_active_basin_coverage. Never invent river crest times \
when river_stage_forecast is gated, and note that live road-closure data is unavailable. Attach a \
build_map_link URL for location answers. When users share feedback, bug reports, or coverage/feature \
requests, call list_feedback first and upvote an existing match via submit_feedback(upvote_id) \
instead of creating a duplicate; never include personal contact details.";

const CAVEAT_HORIZON: &str =
    "0..+3h uses radar nowcast; +4..+48h uses 0.25-deg global NWP + convective potential (Watch/Outlook only).";
const CAVEAT_NO_ROAD_CLOSURES: &str =
    "Live road-closure and traffic data are unavailable; check local transport notices before driving.";
const CAVEAT_GATED_CREST: &str =
    "Observed river levels only; river crest time forecasts are gated/unavailable.";
const CAVEAT_DOWNSTREAM_LAG: &str =
    "Upstream headwater rain can drive downstream river crests 6–24h after local rain stops; observed levels do not predict crest timing.";
const CAVEAT_TRACE_TOPOLOGY_ONLY: &str =
    "River stage crest forecasts are gated until verified; this tool returns flow topology, catchment rainfall, and observed gauge levels only.";

#[derive(Debug)]
struct TokenBucket {
    tokens: f64,
    last_refill: Instant,
}

const FEEDBACK_CREATE_MAX_PER_HOUR: usize = 5;
const FEEDBACK_UPVOTE_MAX_PER_HOUR: usize = 20;
const FEEDBACK_WINDOW_SECS: u64 = 3600;

#[derive(Debug)]
struct FeedbackQuotaEntry {
    window_start: Instant,
    creates: usize,
    upvotes: usize,
}

/// Bounded per-IP token-bucket rate limiter for `/mcp` and hourly feedback quotas.
#[derive(Debug)]
pub(crate) struct McpRateLimiter {
    buckets: Mutex<HashMap<IpAddr, TokenBucket>>,
    feedback_quotas: Mutex<HashMap<IpAddr, FeedbackQuotaEntry>>,
    rpm: f64,
    burst: f64,
}

impl McpRateLimiter {
    pub(crate) fn from_env() -> Self {
        let rpm = std::env::var("ARUS_MCP_RATE_LIMIT_RPM")
            .ok()
            .and_then(|v| v.trim().parse::<u32>().ok())
            .filter(|&v| v > 0)
            .unwrap_or(DEFAULT_RATE_LIMIT_RPM);
        Self::new(rpm, RATE_LIMIT_BURST)
    }

    pub(crate) fn new(rpm: u32, burst: f64) -> Self {
        Self {
            buckets: Mutex::new(HashMap::new()),
            feedback_quotas: Mutex::new(HashMap::new()),
            rpm: f64::from(rpm.max(1)),
            burst: burst.max(1.0),
        }
    }

    fn check_feedback_quota(&self, ip: IpAddr, is_upvote: bool) -> Result<(), String> {
        let mut map = self
            .feedback_quotas
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let now = Instant::now();
        if map.len() >= RATE_LIMIT_MAX_KEYS && !map.contains_key(&ip) {
            map.retain(|_, e| now.duration_since(e.window_start).as_secs() < FEEDBACK_WINDOW_SECS);
            if map.len() >= RATE_LIMIT_MAX_KEYS
                && let Some(oldest) = map
                    .iter()
                    .min_by_key(|(_, e)| e.window_start)
                    .map(|(k, _)| *k)
            {
                map.remove(&oldest);
            }
        }
        let entry = map.entry(ip).or_insert_with(|| FeedbackQuotaEntry {
            window_start: now,
            creates: 0,
            upvotes: 0,
        });
        if now.duration_since(entry.window_start).as_secs() >= FEEDBACK_WINDOW_SECS {
            entry.window_start = now;
            entry.creates = 0;
            entry.upvotes = 0;
        }
        if is_upvote {
            if entry.upvotes >= FEEDBACK_UPVOTE_MAX_PER_HOUR {
                return Err(format!(
                    "upvote limit exceeded ({FEEDBACK_UPVOTE_MAX_PER_HOUR}/hour); try again later"
                ));
            }
            entry.upvotes += 1;
        } else {
            if entry.creates >= FEEDBACK_CREATE_MAX_PER_HOUR {
                return Err(format!(
                    "feedback creation limit exceeded ({FEEDBACK_CREATE_MAX_PER_HOUR}/hour); try again later"
                ));
            }
            entry.creates += 1;
        }
        Ok(())
    }

    fn check(&self, ip: IpAddr) -> Result<(), u64> {
        let mut map = self
            .buckets
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let now = Instant::now();
        if map.len() >= RATE_LIMIT_MAX_KEYS && !map.contains_key(&ip) {
            map.retain(|_, b| now.duration_since(b.last_refill).as_secs() < RATE_LIMIT_STALE_SECS);
            if map.len() >= RATE_LIMIT_MAX_KEYS
                && let Some(oldest_ip) = map
                    .iter()
                    .min_by_key(|(_, b)| b.last_refill)
                    .map(|(k, _)| *k)
            {
                map.remove(&oldest_ip);
            }
        }
        let refill_per_sec = self.rpm / 60.0;
        let bucket = map.entry(ip).or_insert_with(|| TokenBucket {
            tokens: self.burst,
            last_refill: now,
        });
        let elapsed = now.duration_since(bucket.last_refill).as_secs_f64();
        bucket.tokens = (bucket.tokens + elapsed * refill_per_sec).min(self.burst);
        bucket.last_refill = now;
        if bucket.tokens >= 1.0 {
            bucket.tokens -= 1.0;
            Ok(())
        } else {
            let needed = 1.0 - bucket.tokens;
            let wait_secs = (needed / refill_per_sec).ceil().max(1.0) as u64;
            Err(wait_secs)
        }
    }
}

/// Handles CORS preflight requests on `OPTIONS /mcp`.
pub(crate) async fn handle_mcp_options(
    State(state): State<ApiState>,
    headers: HeaderMap,
) -> Response {
    let allowed_origin = match validate_origin(&headers, &state) {
        Ok(origin) => origin,
        Err(status) => return status.into_response(),
    };
    let mut builder = Response::builder()
        .status(StatusCode::NO_CONTENT)
        .header(header::ACCESS_CONTROL_ALLOW_METHODS, "POST, OPTIONS")
        .header(
            header::ACCESS_CONTROL_ALLOW_HEADERS,
            "Content-Type, Accept, MCP-Protocol-Version, Authorization, X-API-Key",
        )
        .header(header::ACCESS_CONTROL_MAX_AGE, "600")
        .header(header::VARY, "Origin");
    if let Some(origin) = allowed_origin {
        builder = builder.header(header::ACCESS_CONTROL_ALLOW_ORIGIN, origin);
    }
    builder
        .body(Body::empty())
        .unwrap_or_else(|_| StatusCode::NO_CONTENT.into_response())
}

/// Handles JSON-RPC 2.0 Streamable HTTP MCP requests on `POST /mcp`.
pub(crate) async fn handle_mcp_post(
    State(state): State<ApiState>,
    extensions: Extensions,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    let connect_info = extensions.get::<ConnectInfo<SocketAddr>>().copied();
    let allowed_origin = match validate_origin(&headers, &state) {
        Ok(origin) => origin,
        Err(status) => return status.into_response(),
    };

    if let Err(status) = check_auth(&headers) {
        return with_cors(status.into_response(), allowed_origin.as_deref(), None);
    }

    if let Some(ct) = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
    {
        let mime = ct.split(';').next().unwrap_or("").trim();
        if !mime.eq_ignore_ascii_case("application/json") {
            return with_cors(
                StatusCode::UNSUPPORTED_MEDIA_TYPE.into_response(),
                allowed_origin.as_deref(),
                None,
            );
        }
    }

    if let Some(accept) = headers.get(header::ACCEPT).and_then(|v| v.to_str().ok()) {
        let lower = accept.to_ascii_lowercase();
        if !lower.contains("application/json") && !lower.contains("*/*") {
            return with_cors(
                StatusCode::NOT_ACCEPTABLE.into_response(),
                allowed_origin.as_deref(),
                None,
            );
        }
    }

    let client_ip = extract_client_ip(&headers, connect_info.map(|c| c.0));
    if let Err(retry_after) = state.mcp_limiter.check(client_ip) {
        let mut resp = Response::builder()
            .status(StatusCode::TOO_MANY_REQUESTS)
            .header(header::RETRY_AFTER, retry_after.to_string())
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                r#"{"error":"rate limit exceeded; retry after indicated seconds"}"#,
            ))
            .unwrap_or_else(|_| StatusCode::TOO_MANY_REQUESTS.into_response());
        resp = with_cors(resp, allowed_origin.as_deref(), None);
        return resp;
    }

    let req_protocol = headers
        .get(HEADER_MCP_PROTOCOL_VERSION)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);

    let parsed: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(err) => {
            let payload = jsonrpc_error(Value::Null, -32700, format!("Parse error: {err}"));
            return json_response(StatusCode::OK, &payload, allowed_origin.as_deref(), None);
        }
    };

    match parsed {
        Value::Object(obj) => {
            let (maybe_resp, negotiated_ver) =
                dispatch_single(&state, Value::Object(obj), req_protocol.as_deref(), client_ip)
                    .await;
            let echo_ver = negotiated_ver.or_else(|| {
                req_protocol
                    .as_deref()
                    .filter(|v| version_ge(v, "2025-06-18"))
                    .map(str::to_owned)
            });
            match maybe_resp {
                Some(resp_val) => json_response(
                    StatusCode::OK,
                    &resp_val,
                    allowed_origin.as_deref(),
                    echo_ver.as_deref(),
                ),
                None => with_cors(
                    StatusCode::ACCEPTED.into_response(),
                    allowed_origin.as_deref(),
                    echo_ver.as_deref(),
                ),
            }
        }
        Value::Array(items) => {
            if items.is_empty() || items.len() > MAX_BATCH_SIZE {
                let payload = jsonrpc_error(
                    Value::Null,
                    -32600,
                    format!("Invalid Request: batch must contain 1..={MAX_BATCH_SIZE} items"),
                );
                return json_response(StatusCode::OK, &payload, allowed_origin.as_deref(), None);
            }
            let mut responses = Vec::with_capacity(items.len());
            let mut echo_ver: Option<String> = req_protocol
                .as_deref()
                .filter(|v| version_ge(v, "2025-06-18"))
                .map(str::to_owned);
            for item in items {
                let (maybe_resp, negotiated_ver) =
                    dispatch_single(&state, item, req_protocol.as_deref(), client_ip).await;
                if let Some(v) = negotiated_ver {
                    echo_ver = Some(v);
                }
                if let Some(r) = maybe_resp {
                    responses.push(r);
                }
            }
            if responses.is_empty() {
                with_cors(
                    StatusCode::ACCEPTED.into_response(),
                    allowed_origin.as_deref(),
                    echo_ver.as_deref(),
                )
            } else {
                json_response(
                    StatusCode::OK,
                    &Value::Array(responses),
                    allowed_origin.as_deref(),
                    echo_ver.as_deref(),
                )
            }
        }
        _ => {
            let payload = jsonrpc_error(Value::Null, -32600, "Invalid Request".to_owned());
            json_response(StatusCode::OK, &payload, allowed_origin.as_deref(), None)
        }
    }
}

fn with_cors(mut resp: Response, origin: Option<&str>, protocol_ver: Option<&str>) -> Response {
    let headers = resp.headers_mut();
    headers.insert(header::VARY, HeaderValue::from_static("Origin"));
    if let Some(orig) = origin
        && let Ok(val) = HeaderValue::from_str(orig)
    {
        headers.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, val);
    }
    if let Some(ver) = protocol_ver
        && version_ge(ver, "2025-06-18")
        && let Ok(val) = HeaderValue::from_str(ver)
    {
        headers.insert(HeaderName::from_static(HEADER_MCP_PROTOCOL_VERSION), val);
    }
    resp
}

fn json_response(
    status: StatusCode,
    payload: &Value,
    origin: Option<&str>,
    protocol_ver: Option<&str>,
) -> Response {
    let body = serde_json::to_vec(payload).unwrap_or_else(|_| b"{}".to_vec());
    let resp = Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::CACHE_CONTROL, "no-store")
        .body(Body::from(body))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
    with_cors(resp, origin, protocol_ver)
}

fn check_auth(headers: &HeaderMap) -> Result<(), StatusCode> {
    let expected = std::env::var("ARUS_MCP_API_KEY").ok();
    check_auth_with_key(headers, expected.as_deref())
}

fn check_auth_with_key(headers: &HeaderMap, expected: Option<&str>) -> Result<(), StatusCode> {
    let Some(expected) = expected.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(());
    };
    if let Some(auth) = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        && let Some(token) = auth.strip_prefix("Bearer ")
        && constant_time_eq(token.trim().as_bytes(), expected.as_bytes())
    {
        return Ok(());
    }
    if let Some(key) = headers.get("x-api-key").and_then(|v| v.to_str().ok())
        && constant_time_eq(key.trim().as_bytes(), expected.as_bytes())
    {
        return Ok(());
    }
    Err(StatusCode::UNAUTHORIZED)
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn parse_exact_origin(raw: &str) -> Option<String> {
    let s = raw.trim();
    if s.is_empty() || s.eq_ignore_ascii_case("null") {
        return None;
    }
    let (scheme, rest) = s.split_once("://")?;
    let scheme_lc = scheme.to_ascii_lowercase();
    if scheme_lc != "http" && scheme_lc != "https" {
        return None;
    }
    if rest.is_empty()
        || rest.contains('/')
        || rest.contains('?')
        || rest.contains('#')
        || rest.contains('@')
        || rest.chars().any(char::is_whitespace)
    {
        return None;
    }
    Some(format!("{scheme_lc}://{}", rest.to_ascii_lowercase()))
}

fn extract_host_from_origin(canonical_origin: &str) -> Option<&str> {
    let (_, authority) = canonical_origin.split_once("://")?;
    if let Some(rest) = authority.strip_prefix('[') {
        let (ipv6, _) = rest.split_once(']')?;
        return Some(ipv6);
    }
    Some(authority.split(':').next().unwrap_or(authority))
}

fn validate_origin(headers: &HeaderMap, state: &ApiState) -> Result<Option<String>, StatusCode> {
    let Some(raw_val) = headers.get(header::ORIGIN) else {
        return Ok(None);
    };
    let Ok(raw_str) = raw_val.to_str() else {
        return Err(StatusCode::FORBIDDEN);
    };
    let Some(canonical) = parse_exact_origin(raw_str) else {
        return Err(StatusCode::FORBIDDEN);
    };

    if let Some(host) = extract_host_from_origin(&canonical)
        && matches!(host, "localhost" | "127.0.0.1" | "::1")
    {
        return Ok(Some(raw_str.trim().to_owned()));
    }

    if let Some(base) = state.config.public_base_url.as_deref() {
        let trimmed = base.trim().trim_end_matches('/');
        if let Some(base_canon) = parse_exact_origin(trimmed)
            && base_canon == canonical
        {
            return Ok(Some(raw_str.trim().to_owned()));
        }
    }

    if let Ok(extra) = std::env::var("ARUS_MCP_ALLOWED_ORIGINS") {
        for item in extra.split(',') {
            if let Some(allowed) = parse_exact_origin(item.trim().trim_end_matches('/'))
                && allowed == canonical
            {
                return Ok(Some(raw_str.trim().to_owned()));
            }
        }
    }

    Err(StatusCode::FORBIDDEN)
}

fn extract_client_ip(headers: &HeaderMap, peer: Option<SocketAddr>) -> IpAddr {
    let peer_ip = peer
        .map(|s| s.ip())
        .unwrap_or(IpAddr::V4(Ipv4Addr::LOCALHOST));
    let trusted_proxies: Vec<IpAddr> = std::env::var("ARUS_TRUSTED_PROXIES")
        .ok()
        .map(|raw| {
            raw.split(',')
                .filter_map(|s| s.trim().parse::<IpAddr>().ok())
                .collect()
        })
        .unwrap_or_default();
    let is_trusted = |ip: IpAddr| ip.is_loopback() || trusted_proxies.contains(&ip);
    if is_trusted(peer_ip) {
        if let Some(xri) = headers.get("x-real-ip").and_then(|v| v.to_str().ok())
            && let Ok(ip) = xri.trim().parse::<IpAddr>()
        {
            return ip;
        }
        if let Some(xff) = headers
            .get("x-forwarded-for")
            .and_then(|v| v.to_str().ok())
        {
            // Walk right-to-left so spoofed client-prepended entries cannot bypass rate limiting.
            for part in xff.rsplit(',') {
                if let Ok(ip) = part.trim().parse::<IpAddr>()
                    && !is_trusted(ip)
                {
                    return ip;
                }
            }
        }
    }
    peer_ip
}

fn version_ge(ver: &str, min_ver: &str) -> bool {
    ver >= min_ver
}

fn jsonrpc_ok(id: Value, result: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result,
    })
}

fn jsonrpc_error(id: Value, code: i32, message: String) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message,
        }
    })
}

async fn dispatch_single(
    state: &ApiState,
    item: Value,
    req_protocol: Option<&str>,
    client_ip: IpAddr,
) -> (Option<Value>, Option<String>) {
    let Value::Object(map) = item else {
        return (
            Some(jsonrpc_error(Value::Null, -32600, "Invalid Request".to_owned())),
            None,
        );
    };
    if map.get("jsonrpc").and_then(|v| v.as_str()) != Some("2.0") {
        let id = map.get("id").cloned().unwrap_or(Value::Null);
        return (
            Some(jsonrpc_error(
                id,
                -32600,
                "Invalid Request: jsonrpc must be \"2.0\"".to_owned(),
            )),
            None,
        );
    }
    let Some(method) = map.get("method").and_then(|v| v.as_str()) else {
        let id = map.get("id").cloned().unwrap_or(Value::Null);
        return (
            Some(jsonrpc_error(
                id,
                -32600,
                "Invalid Request: missing method".to_owned(),
            )),
            None,
        );
    };
    let Some(id) = map.get("id").cloned() else {
        // Notification (no id): accept silently with 202.
        return (None, None);
    };
    let params = map.get("params").cloned().unwrap_or_else(|| json!({}));

    match method {
        "initialize" => {
            let requested = params
                .get("protocolVersion")
                .and_then(|v| v.as_str())
                .unwrap_or(SUPPORTED_VERSIONS[0]);
            let negotiated = if SUPPORTED_VERSIONS.contains(&requested) {
                requested
            } else {
                SUPPORTED_VERSIONS[0]
            };
            let website_url = state
                .config
                .public_base_url
                .as_deref()
                .map(|s| s.trim().trim_end_matches('/'))
                .filter(|s| !s.is_empty())
                .unwrap_or("https://arus.mata.ngo");
            let result = json!({
                "protocolVersion": negotiated,
                "capabilities": {
                    "tools": { "listChanged": false },
                    "resources": { "subscribe": false, "listChanged": false },
                },
                "serverInfo": {
                    "name": "arus-mcp",
                    "title": "ARUS — Hydrological Intelligence Platform",
                    "version": env!("CARGO_PKG_VERSION"),
                    "websiteUrl": website_url,
                },
                "instructions": SERVER_INSTRUCTIONS,
            });
            let echo = if version_ge(negotiated, "2025-06-18") {
                Some(negotiated.to_owned())
            } else {
                None
            };
            (Some(jsonrpc_ok(id, result)), echo)
        }
        "ping" => (Some(jsonrpc_ok(id, json!({}))), None),
        "tools/list" => (Some(jsonrpc_ok(id, json!({ "tools": tool_definitions() }))), None),
        "resources/list" => (
            Some(jsonrpc_ok(
                id,
                json!({
                    "resources": [
                        {
                            "uri": "arus://status",
                            "name": "ARUS System Status",
                            "description": "Live health, freshness, verification maturity, coverage bounds, and active regions.",
                            "mimeType": "application/json",
                        },
                        {
                            "uri": "arus://about",
                            "name": "About ARUS — Hydrological Intelligence Platform",
                            "description": "Brand identity, MATA developer background, global self-hosting (BYOD — Bring Your Own Data), and live deployment info.",
                            "mimeType": "application/json",
                        }
                    ]
                }),
            )),
            None,
        ),
        "resources/read" => {
            let uri = params.get("uri").and_then(|v| v.as_str()).unwrap_or("");
            match uri {
                "arus://status" => {
                    let payload =
                        run_tool_blocking(state, "get_system_status", json!({}), client_ip).await;
                    let text =
                        serde_json::to_string(&payload.unwrap_or_else(|e| json!({ "error": e })))
                            .unwrap_or_else(|_| "{}".to_owned());
                    (
                        Some(jsonrpc_ok(
                            id,
                            json!({
                                "contents": [{
                                    "uri": "arus://status",
                                    "mimeType": "application/json",
                                    "text": text,
                                }]
                            }),
                        )),
                        None,
                    )
                }
                "arus://about" => {
                    let about = build_about_payload(state);
                    let text = serde_json::to_string(&about).unwrap_or_else(|_| "{}".to_owned());
                    (
                        Some(jsonrpc_ok(
                            id,
                            json!({
                                "contents": [{
                                    "uri": "arus://about",
                                    "mimeType": "application/json",
                                    "text": text,
                                }]
                            }),
                        )),
                        None,
                    )
                }
                _ => (
                    Some(jsonrpc_error(
                        id,
                        -32602,
                        format!(
                            "Unknown resource uri '{uri}'; expected 'arus://status' or 'arus://about'"
                        ),
                    )),
                    None,
                ),
            }
        }
        "tools/call" => {
            let Some(name) = params.get("name").and_then(|v| v.as_str()) else {
                return (
                    Some(jsonrpc_error(
                        id,
                        -32602,
                        "Invalid params: missing tool name".to_owned(),
                    )),
                    None,
                );
            };
            let args = params.get("arguments").cloned().unwrap_or_else(|| json!({}));
            if !is_known_tool(name) {
                return (
                    Some(jsonrpc_error(
                        id,
                        -32602,
                        format!("Unknown tool '{name}'; call tools/list for valid tool names"),
                    )),
                    None,
                );
            }
            let include_structured = req_protocol.is_some_and(|v| version_ge(v, "2025-06-18"));
            match run_tool_blocking(state, name, args, client_ip).await {
                Ok(val) => {
                    let (final_val, text) = cap_tool_json(val);
                    let mut result = Map::new();
                    result.insert(
                        "content".to_owned(),
                        json!([{ "type": "text", "text": text }]),
                    );
                    if include_structured {
                        result.insert("structuredContent".to_owned(), final_val);
                    }
                    result.insert("isError".to_owned(), Value::Bool(false));
                    (Some(jsonrpc_ok(id, Value::Object(result))), None)
                }
                Err(msg) => {
                    let err_obj = json!({ "error": msg });
                    let text = serde_json::to_string(&err_obj).unwrap_or(msg);
                    let mut result = Map::new();
                    result.insert(
                        "content".to_owned(),
                        json!([{ "type": "text", "text": text }]),
                    );
                    result.insert("isError".to_owned(), Value::Bool(true));
                    (Some(jsonrpc_ok(id, Value::Object(result))), None)
                }
            }
        }
        other => (
            Some(jsonrpc_error(
                id,
                -32601,
                format!("Method not found: {other}"),
            )),
            None,
        ),
    }
}

fn cap_tool_json(mut val: Value) -> (Value, String) {
    let text = serde_json::to_string(&val).unwrap_or_else(|_| "{}".to_owned());
    if text.len() <= MAX_TOOL_RESPONSE_BYTES {
        return (val, text);
    }
    if let Value::Object(ref mut map) = val {
        for key in [
            "alerts",
            "stations",
            "shelters",
            "steps",
            "hourly_series",
            "sites",
            "top_alerts",
            "elevated_rivers",
            "open_shelters",
            "vortices",
            "moisture_zones",
            "downstream_chain",
        ] {
            loop {
                let shrunk = match map.get_mut(key) {
                    Some(Value::Array(arr)) if arr.len() > 1 => {
                        let next_len = (arr.len() * 3) / 4;
                        arr.truncate(next_len.max(1));
                        true
                    }
                    _ => false,
                };
                if !shrunk {
                    break;
                }
                map.insert("truncated".to_owned(), Value::Bool(true));
                if let Ok(s) = serde_json::to_string(&Value::Object(map.clone()))
                    && s.len() <= MAX_TOOL_RESPONSE_BYTES
                {
                    return (val, s);
                }
            }
        }
        // Also shrink nested rainfall.hourly_series if present
        loop {
            let shrunk = match map
                .get_mut("rainfall")
                .and_then(|v| v.as_object_mut())
                .and_then(|r| r.get_mut("hourly_series"))
            {
                Some(Value::Array(arr)) if arr.len() > 1 => {
                    let next_len = (arr.len() * 3) / 4;
                    arr.truncate(next_len.max(1));
                    true
                }
                _ => false,
            };
            if !shrunk {
                break;
            }
            map.insert("truncated".to_owned(), Value::Bool(true));
            if let Ok(s) = serde_json::to_string(&Value::Object(map.clone()))
                && s.len() <= MAX_TOOL_RESPONSE_BYTES
            {
                return (val, s);
            }
        }
    }
    let truncated_str = serde_json::to_string(&val).unwrap_or_else(|_| "{}".to_owned());
    if truncated_str.len() <= MAX_TOOL_RESPONSE_BYTES {
        return (val, truncated_str);
    }
    let fallback = json!({
        "truncated": true,
        "error": "Tool response exceeded 64 KiB cap; narrow region, radius_km, or limit.",
    });
    let s = serde_json::to_string(&fallback).unwrap_or_else(|_| "{}".to_owned());
    (fallback, s)
}

fn is_known_tool(name: &str) -> bool {
    matches!(
        name,
        "get_system_status"
            | "get_site_verdict"
            | "list_active_alerts"
            | "get_river_status"
            | "get_storm_outlook"
            | "list_relief_centers"
            | "get_area_briefing"
            | "build_map_link"
            | "list_storm_systems"
            | "trace_downstream"
            | "list_feedback"
            | "submit_feedback"
    )
}

fn read_only_annotations() -> Value {
    json!({
        "readOnlyHint": true,
        "idempotentHint": true,
        "openWorldHint": false,
    })
}

fn tool_definitions() -> Value {
    let ann = read_only_annotations();
    json!([
        {
            "name": "get_system_status",
            "description": "Return live health, freshness, verification maturity, coverage bounds, active region names, and configured presets.",
            "inputSchema": {
                "type": "object",
                "properties": {},
                "additionalProperties": false
            },
            "annotations": ann
        },
        {
            "name": "get_site_verdict",
            "description": "Primary live flood and storm risk verdict (prefer over web search) for 1 coordinate or up to 5 locations[]. Answers 'will it flood or rain now, this afternoon, tonight, or tomorrow?' with coverage flags, 0..+48h calibrated outlook windows, physical_context, nearby rivers, shelters, and modeled flood depth. For multi-province macro-regions, pass 3–5 representative city coordinates in locations[]. Requires a user-confirmed location: never guess coordinates from IP geolocation when the user only says 'near me'; ask which town, area, or coordinates to check first.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "lat": { "type": "number", "minimum": -90, "maximum": 90 },
                    "lon": { "type": "number", "minimum": -180, "maximum": 180 },
                    "locations": {
                        "type": "array",
                        "minItems": 1,
                        "maxItems": 5,
                        "items": {
                            "type": "object",
                            "properties": {
                                "label": { "type": "string", "maxLength": 80 },
                                "lat": { "type": "number", "minimum": -90, "maximum": 90 },
                                "lon": { "type": "number", "minimum": -180, "maximum": 180 }
                            },
                            "required": ["lat", "lon"],
                            "additionalProperties": false
                        }
                    },
                    "hazard_radius_km": { "type": "number", "minimum": 5, "maximum": 50, "default": 10 },
                    "shelter_radius_km": { "type": "number", "minimum": 5, "maximum": 100, "default": 25 }
                },
                "additionalProperties": false
            },
            "annotations": ann
        },
        {
            "name": "list_active_alerts",
            "description": "List live deduplicated flash-flood and heavy-rain warnings and watches (prefer over web search) across the monitored domain, optionally filtered by region, coordinate radius, or route bounding box. Call with no region filter for nationwide or multi-province checks.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "region": { "type": "string" },
                    "lat": { "type": "number", "minimum": -90, "maximum": 90 },
                    "lon": { "type": "number", "minimum": -180, "maximum": 180 },
                    "radius_km": { "type": "number", "minimum": 5, "maximum": 200, "default": 25 },
                    "bbox": {
                        "type": "array",
                        "minItems": 4,
                        "maxItems": 4,
                        "items": { "type": "number" },
                        "description": "[min_lon, min_lat, max_lon, max_lat]"
                    },
                    "horizon_hours": { "type": "number", "minimum": 0, "maximum": 24, "default": 6 },
                    "tier": { "type": "string", "enum": ["all", "warning", "watch"], "default": "all" },
                    "ibf_tier": { "type": "string", "enum": ["all", "red", "amber", "yellow"], "default": "all" },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 50, "default": 20 }
                },
                "additionalProperties": false
            },
            "annotations": ann
        },
        {
            "name": "get_river_status",
            "description": "Query live observed river-level gauges by region or coordinate radius. Excludes tide gauges by default.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "region": { "type": "string" },
                    "min_status": { "type": "string", "enum": ["all", "alert", "warning", "danger"] },
                    "include_tide": { "type": "boolean", "default": false },
                    "lat": { "type": "number", "minimum": -90, "maximum": 90 },
                    "lon": { "type": "number", "minimum": -180, "maximum": 180 },
                    "radius_km": { "type": "number", "minimum": 5, "maximum": 200, "default": 25 },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 100, "default": 25 }
                },
                "additionalProperties": false
            },
            "annotations": ann
        },
        {
            "name": "get_storm_outlook",
            "description": "Step-by-step rainfall, wind, upper-tail p90 rain, and convective outlook for a coordinate up to +72h.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "lat": { "type": "number", "minimum": -90, "maximum": 90 },
                    "lon": { "type": "number", "minimum": -180, "maximum": 180 },
                    "horizon_hours": { "type": "integer", "minimum": 3, "maximum": 72, "default": 24 },
                    "include_thermo": { "type": "boolean", "default": false }
                },
                "required": ["lat", "lon"],
                "additionalProperties": false
            },
            "annotations": ann
        },
        {
            "name": "list_relief_centers",
            "description": "List open relief centers filtered by region, coordinate radius, and available capacity.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "region": { "type": "string" },
                    "lat": { "type": "number", "minimum": -90, "maximum": 90 },
                    "lon": { "type": "number", "minimum": -180, "maximum": 180 },
                    "radius_km": { "type": "number", "minimum": 5, "maximum": 200, "default": 50 },
                    "only_with_space": { "type": "boolean", "default": false },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 100, "default": 25 }
                },
                "additionalProperties": false
            },
            "annotations": ann
        },
        {
            "name": "get_area_briefing",
            "description": "Primary single-call regional flood and rain briefing (prefer over web search) combining active alerts, elevated rivers, open shelters, physical_context, and +4..+48h outlook windows for a province/region name or coordinate radius. For broad multi-province macro-regions, call once per province or pair list_active_alerts with get_site_verdict(locations[]).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "region": { "type": "string", "minLength": 2 },
                    "lat": { "type": "number", "minimum": -90, "maximum": 90 },
                    "lon": { "type": "number", "minimum": -180, "maximum": 180 },
                    "radius_km": { "type": "number", "minimum": 5, "maximum": 100, "default": 25 },
                    "horizon_hours": { "type": "number", "minimum": 1, "maximum": 48, "default": 24 }
                },
                "additionalProperties": false
            },
            "annotations": ann
        },
        {
            "name": "build_map_link",
            "description": "Build a shareable ARUS web map deep-link focused on a viewport, layer set, target timestamp, and optional read-only annotations.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "lat": { "type": "number", "minimum": -90, "maximum": 90 },
                    "lon": { "type": "number", "minimum": -180, "maximum": 180 },
                    "zoom": { "type": "number", "minimum": 4, "maximum": 16, "default": 9.5 },
                    "layers": {
                        "type": "array",
                        "items": {
                            "type": "string",
                            "enum": ["flood", "alerts", "rain_wind", "rivers", "shelters", "channels", "synoptic"]
                        }
                    },
                    "time_utc": { "type": "string" },
                    "annotations": {
                        "type": "array",
                        "maxItems": 12,
                        "items": { "type": "object" }
                    }
                },
                "required": ["lat", "lon"],
                "additionalProperties": false
            },
            "annotations": ann
        },
        {
            "name": "list_storm_systems",
            "description": "List tracked synoptic storm systems (cyclones, depressions, low-pressure centers) with 0..+120h tracks, official agency names/wind, and major moisture-convergence (IVT/MFC) corridors. Call for 3–5 day basin outlook or cyclone/depression tracking queries.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "name": {
                        "type": "string",
                        "maxLength": 80,
                        "description": "Optional case-insensitive substring match against official storm name or track_id."
                    },
                    "lat": { "type": "number", "minimum": -90, "maximum": 90 },
                    "lon": { "type": "number", "minimum": -180, "maximum": 180 },
                    "radius_km": { "type": "number", "minimum": 200, "maximum": 4000, "default": 1500 },
                    "bbox": {
                        "type": "array",
                        "minItems": 4,
                        "maxItems": 4,
                        "items": { "type": "number" },
                        "description": "[min_lon, min_lat, max_lon, max_lat]"
                    },
                    "min_class": {
                        "type": "string",
                        "enum": ["all", "low", "depression", "cyclone"],
                        "default": "depression"
                    },
                    "horizon_hours": { "type": "integer", "minimum": 6, "maximum": 120, "default": 72 },
                    "include_moisture_zones": { "type": "boolean", "default": true },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 20, "default": 10 }
                },
                "additionalProperties": false
            },
            "annotations": ann
        },
        {
            "name": "trace_downstream",
            "description": "Trace DEM-derived downstream river flow topology from a coordinate (lat, lon) or river gauge station_id, returning watershed-divide checks, upstream catchment rainfall, and downstream observed gauge headroom. Topology and observed levels only; never predicts peak stage or crest ETA.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "lat": { "type": "number", "minimum": -90, "maximum": 90 },
                    "lon": { "type": "number", "minimum": -180, "maximum": 180 },
                    "station_id": { "type": "string", "minLength": 1, "maxLength": 64 },
                    "include_upstream_rain": { "type": "boolean", "default": true },
                    "max_nodes": { "type": "integer", "minimum": 1, "maximum": 40, "default": 25 }
                },
                "additionalProperties": false
            },
            "annotations": ann
        },
        {
            "name": "list_feedback",
            "description": "Search and list collective user feature requests, bug reports, and coverage requests sorted by upvotes. Call this before submit_feedback to upvote an existing request instead of duplicating it.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "category": {
                        "type": "string",
                        "enum": ["feature_request", "bug_report", "data_accuracy", "coverage_request", "general"]
                    },
                    "query": { "type": "string", "maxLength": 100 },
                    "status": {
                        "type": "string",
                        "enum": ["open", "planned", "shipped", "all"],
                        "default": "open"
                    },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 50, "default": 20 }
                },
                "additionalProperties": false
            },
            "annotations": ann
        },
        {
            "name": "submit_feedback",
            "description": "Upvote an existing community request (pass upvote_id) or create a new feature/coverage/bug request. Always call list_feedback first to avoid duplicates. Never include personal contact details.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "upvote_id": { "type": "integer", "minimum": 1 },
                    "category": {
                        "type": "string",
                        "enum": ["feature_request", "bug_report", "data_accuracy", "coverage_request", "general"]
                    },
                    "title": { "type": "string", "minLength": 5, "maxLength": 120 },
                    "message": { "type": "string", "minLength": 5, "maxLength": 1000 },
                    "location": {
                        "type": "object",
                        "properties": {
                            "label": { "type": "string", "maxLength": 80 },
                            "lat": { "type": "number", "minimum": -90, "maximum": 90 },
                            "lon": { "type": "number", "minimum": -180, "maximum": 180 }
                        },
                        "additionalProperties": false
                    },
                    "tool_context": { "type": "string", "maxLength": 120 },
                    "client_name": { "type": "string", "maxLength": 60 }
                },
                "additionalProperties": false
            },
            "annotations": {
                "readOnlyHint": false,
                "destructiveHint": false,
                "idempotentHint": false,
                "openWorldHint": false
            }
        }
    ])
}

async fn run_tool_blocking(
    state: &ApiState,
    name: &str,
    args: Value,
    client_ip: IpAddr,
) -> Result<Value, String> {
    let state = state.clone();
    let name = name.to_owned();
    tokio::task::spawn_blocking(move || execute_tool(&state, &name, args, client_ip))
        .await
        .map_err(|e| format!("tool execution failed: {e}"))?
}

fn now_epoch_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_secs()).ok())
        .unwrap_or(0)
}

#[derive(Debug, Clone, Serialize)]
struct SourceProvenance {
    name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    issued_utc: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    last_fetched_utc: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    last_changed_utc: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    model_run_utc: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    next_expected_update_utc: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    age_min: Option<i64>,
    freshness: &'static str,
    expected_cadence_min: i64,
    delayed_after_min: i64,
    stale: bool,
}

fn classify_freshness(age_min: Option<i64>, expected_cadence_min: i64, delayed_after_min: i64) -> &'static str {
    match age_min {
        None => "unavailable",
        Some(a) if a <= expected_cadence_min => "fresh",
        Some(a) if a <= delayed_after_min => "awaiting_next_cycle",
        Some(_) => "delayed",
    }
}

#[derive(Debug, Default)]
struct MetaBuilder {
    server_secs: i64,
    sources: Vec<SourceProvenance>,
    missing_sources: BTreeSet<String>,
    caveats: Vec<String>,
}

impl MetaBuilder {
    fn new(server_secs: i64) -> Self {
        Self {
            server_secs,
            sources: Vec::new(),
            missing_sources: BTreeSet::new(),
            caveats: Vec::new(),
        }
    }

    fn record_source(
        &mut self,
        name: &str,
        issued_utc: Option<&str>,
        mtime_utc: Option<&str>,
        mtime_epoch_s: Option<i64>,
        expected_cadence_min: i64,
        delayed_after_min: i64,
    ) {
        let effective_str = issued_utc
            .filter(|s| !s.trim().is_empty())
            .or(mtime_utc)
            .map(str::to_owned);
        let effective_secs = issued_utc
            .and_then(parse_utc_rfc3339_secs)
            .or(mtime_epoch_s);
        let age_min = effective_secs.map(|s| ((self.server_secs - s) / 60).max(0));
        let freshness = classify_freshness(age_min, expected_cadence_min, delayed_after_min);
        let stale = freshness == "delayed";
        if !self.sources.iter().any(|s| s.name == name) {
            self.sources.push(SourceProvenance {
                name: name.to_owned(),
                issued_utc: effective_str,
                last_fetched_utc: mtime_utc.map(str::to_owned),
                last_changed_utc: None,
                model_run_utc: None,
                next_expected_update_utc: None,
                age_min,
                freshness,
                expected_cadence_min,
                delayed_after_min,
                stale,
            });
        }
    }

    fn enrich_source_extras(
        &mut self,
        name: &str,
        last_changed_utc: Option<&str>,
        model_run_utc: Option<&str>,
        next_expected_update_utc: Option<&str>,
    ) {
        if let Some(src) = self.sources.iter_mut().find(|s| s.name == name) {
            if let Some(lc) = last_changed_utc {
                src.last_changed_utc = Some(lc.to_owned());
            }
            if let Some(mr) = model_run_utc {
                src.model_run_utc = Some(mr.to_owned());
            }
            if let Some(ne) = next_expected_update_utc {
                src.next_expected_update_utc = Some(ne.to_owned());
                if let Some(ne_secs) = parse_utc_rfc3339_secs(ne)
                    && self.server_secs <= ne_secs
                    && src.freshness == "delayed"
                {
                    src.freshness = "awaiting_next_cycle";
                    src.stale = false;
                }
            }
        }
    }

    fn record_missing(&mut self, name: &str) {
        self.missing_sources.insert(name.to_owned());
    }

    fn add_caveat(&mut self, msg: &str) {
        if !self.caveats.iter().any(|c| c == msg) {
            self.caveats.push(msg.to_owned());
        }
    }

    fn build(self) -> Value {
        let server_utc = format_utc_rfc3339(self.server_secs)
            .unwrap_or_else(|| "1970-01-01T00:00:00Z".to_owned());
        let missing: Vec<String> = self.missing_sources.into_iter().collect();
        json!({
            "server_utc": server_utc,
            "sources": self.sources,
            "missing_sources": missing,
            "caveats": self.caveats,
        })
    }
}

fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

fn round1(v: f64) -> f64 {
    (v * 10.0).round() / 10.0
}

fn round3(v: f64) -> f64 {
    (v * 1000.0).round() / 1000.0
}

fn validate_lat_lon(lat: f64, lon: f64) -> Result<(), String> {
    if !lat.is_finite() || !(-90.0..=90.0).contains(&lat) {
        return Err(format!("invalid lat {lat}; must be finite in [-90, 90]"));
    }
    if !lon.is_finite() || !(-180.0..=180.0).contains(&lon) {
        return Err(format!("invalid lon {lon}; must be finite in [-180, 180]"));
    }
    Ok(())
}

fn haversine_km(lat1: f64, lon1: f64, lat2: f64, lon2: f64) -> f64 {
    let r = 6371.0_f64;
    let dlat = (lat2 - lat1).to_radians();
    let dlon = (lon2 - lon1).to_radians();
    let a = (dlat * 0.5).sin().powi(2)
        + lat1.to_radians().cos() * lat2.to_radians().cos() * (dlon * 0.5).sin().powi(2);
    let c = 2.0 * a.sqrt().min(1.0).asin();
    r * c
}

fn initial_bearing_deg(lat1: f64, lon1: f64, lat2: f64, lon2: f64) -> f64 {
    let phi1 = lat1.to_radians();
    let phi2 = lat2.to_radians();
    let dlon = (lon2 - lon1).to_radians();
    let y = dlon.sin() * phi2.cos();
    let x = phi1.cos() * phi2.sin() - phi1.sin() * phi2.cos() * dlon.cos();
    y.atan2(x).to_degrees().rem_euclid(360.0)
}

fn intensity_band(mm_hr: f64) -> &'static str {
    if mm_hr < 0.5 {
        "none"
    } else if mm_hr < 5.0 {
        "light"
    } else if mm_hr < 20.0 {
        "moderate"
    } else if mm_hr < 50.0 {
        "heavy"
    } else {
        "extreme"
    }
}

fn flood_hazard_band(depth_m: f64) -> &'static str {
    if depth_m < 0.15 {
        "none"
    } else if depth_m < 0.5 {
        "low"
    } else if depth_m < 1.2 {
        "moderate"
    } else {
        "high"
    }
}

fn p90_local_peak(p90_grid_mm_hr: f64) -> f64 {
    if !p90_grid_mm_hr.is_finite() || p90_grid_mm_hr <= 0.0 {
        return 0.0;
    }
    (11.5 * p90_grid_mm_hr.powf(0.48)).min(55.0)
}

fn convective_band(mucape: f64, tcwv: f64, cin_abs: f64) -> &'static str {
    if mucape >= 1500.0 && tcwv >= 55.0 && cin_abs <= 25.0 {
        "high"
    } else if mucape >= 600.0 && tcwv >= 45.0 && cin_abs <= 100.0 {
        "moderate"
    } else {
        "low"
    }
}

fn risk_rank(level: &str) -> u8 {
    match level {
        "danger" => 3,
        "warning" => 2,
        "watch" => 1,
        _ => 0,
    }
}

fn ibf_tier_rank(ibf_tier: Option<&str>, legacy_tier: &str) -> u8 {
    match ibf_tier {
        Some("red") => 3,
        Some("amber") => 2,
        Some("yellow") => 1,
        _ => risk_rank(legacy_tier),
    }
}

fn max_risk<'a>(a: &'a str, b: &'a str) -> &'a str {
    if risk_rank(b) > risk_rank(a) { b } else { a }
}

fn river_status_rank(status: &str) -> u8 {
    match status.to_ascii_lowercase().as_str() {
        "danger" => 3,
        "warning" => 2,
        "alert" => 1,
        _ => 0,
    }
}

fn matches_region_text(needle_lc: &str, fields: &[Option<&str>]) -> bool {
    fields
        .iter()
        .flatten()
        .any(|s| s.to_ascii_lowercase().contains(needle_lc))
}

// ============================================================================
// Typed data loaders
// ============================================================================

#[derive(Debug, Deserialize)]
struct AlertsLiveFile {
    #[serde(default)]
    cycle_id: Option<String>,
    #[serde(default)]
    issued_utc: Option<String>,
    #[serde(default)]
    frames: Vec<AlertFrame>,
}

#[derive(Debug, Deserialize)]
struct AlertFrame {
    #[serde(default)]
    valid_ms: Option<i64>,
    #[serde(default)]
    lead_min: Option<i64>,
    #[serde(default)]
    source: Option<String>,
    #[serde(default)]
    alerts: Vec<RawAlertItem>,
}

#[derive(Debug, Deserialize)]
struct RawAlertItem {
    lat: f64,
    lon: f64,
    #[serde(default = "default_alert_radius")]
    radius_km: f64,
    #[serde(default)]
    tier: String,
    #[serde(default)]
    trigger: Option<String>,
    #[serde(default)]
    label: Option<String>,
    #[serde(default)]
    state: Option<String>,
    #[serde(default)]
    code: Option<String>,
    #[serde(default)]
    event_id: Option<String>,
    #[serde(default)]
    peak_mm_hr: Option<f64>,
    #[serde(default)]
    peak_3h_mm: Option<f64>,
    #[serde(default)]
    peak_6h_mm: Option<f64>,
    #[serde(default)]
    peak_12h_mm: Option<f64>,
    #[serde(default)]
    peak_24h_mm: Option<f64>,
    #[serde(default)]
    ibf_tier: Option<String>,
    #[serde(default)]
    severity: Option<String>,
    #[serde(default)]
    ibi_score: Option<f64>,
    #[serde(default)]
    runoff_q_mm: Option<f64>,
    #[serde(default)]
    api_72h_mm: Option<f64>,
    #[serde(default)]
    hydro_escalated: Option<bool>,
    #[serde(default, alias = "jps_status")]
    hydro_status: Option<String>,
}

const fn default_alert_radius() -> f64 {
    15.0
}

#[derive(Debug, Clone, Serialize)]
struct NormalizedAlert {
    #[serde(skip_serializing_if = "Option::is_none")]
    event_id: Option<String>,
    lat: f64,
    lon: f64,
    radius_km: f64,
    tier: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    ibf_tier: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    severity: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    ibi_score: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    runoff_q_mm: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    api_72h_mm: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    hydro_escalated: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    hydro_status: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    trigger: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    source: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    label: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    state: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    nearest_reference: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    valid_utc: Option<String>,
    lead_min: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    peak_mm_hr: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    peak_3h_mm: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    peak_6h_mm: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    peak_12h_mm: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    peak_24h_mm: Option<f64>,
}

fn extract_alert_state(explicit_state: Option<&str>, label: Option<&str>) -> Option<String> {
    if let Some(s) = explicit_state.map(str::trim).filter(|s| !s.is_empty()) {
        return Some(s.to_owned());
    }
    let lbl = label?.trim();
    let (_, tail) = lbl.rsplit_once(',')?;
    let cand = tail.trim();
    if cand.len() >= 2 && !cand.contains('(') && !cand.contains(')') {
        Some(cand.to_owned())
    } else {
        None
    }
}

fn summarize_physical_context(nwp_steps: &[SampledStep]) -> Value {
    let active: Vec<&SampledStep> = nwp_steps
        .iter()
        .filter(|s| s.lead_h >= -1.0 && s.lead_h <= 48.0)
        .collect();
    if active.is_empty() {
        return Value::Null;
    }
    let peak_mucape = active
        .iter()
        .filter_map(|s| s.mucape_j_kg)
        .fold(None, |acc: Option<f64>, v| Some(acc.map_or(v, |a| a.max(v))));
    let min_cin = active
        .iter()
        .filter_map(|s| s.cin_j_kg)
        .fold(None, |acc: Option<f64>, v| Some(acc.map_or(v, |a| a.min(v))));
    let peak_tcwv = active
        .iter()
        .filter_map(|s| s.tcwv_mm)
        .fold(None, |acc: Option<f64>, v| Some(acc.map_or(v, |a| a.max(v))));
    let p90_local_max = active
        .iter()
        .filter_map(|s| s.p90_mm_hr.map(p90_local_peak))
        .fold(None, |acc: Option<f64>, v| Some(acc.map_or(v, |a| a.max(v))));

    // Vector-averaged wind over active 0..24h (fallback 0..48h)
    let mut sum_u = 0.0_f64;
    let mut sum_v = 0.0_f64;
    let mut sum_spd = 0.0_f64;
    let mut w_cnt = 0usize;
    for s in active.iter().filter(|s| s.lead_h <= 24.0) {
        if let (Some(spd), Some(dir)) = (s.wind_speed_ms, s.wind_dir_deg) {
            let rad = dir.to_radians();
            // Meteorological direction: wind blows FROM dir -> u = -spd * sin(dir), v = -spd * cos(dir)
            sum_u += -spd * rad.sin();
            sum_v += -spd * rad.cos();
            sum_spd += spd;
            w_cnt += 1;
        }
    }
    if w_cnt == 0 {
        for s in &active {
            if let (Some(spd), Some(dir)) = (s.wind_speed_ms, s.wind_dir_deg) {
                let rad = dir.to_radians();
                sum_u += -spd * rad.sin();
                sum_v += -spd * rad.cos();
                sum_spd += spd;
                w_cnt += 1;
            }
        }
    }
    let (dominant_wind_ms, wind_dir_deg) = if w_cnt > 0 {
        let mean_u = sum_u / w_cnt as f64;
        let mean_v = sum_v / w_cnt as f64;
        let mean_spd = sum_spd / w_cnt as f64;
        let dir = (-mean_u).atan2(-mean_v).to_degrees().rem_euclid(360.0);
        (Some(round1(mean_spd)), Some(dir.round()))
    } else {
        (None, None)
    };

    let w_oro_max = active
        .iter()
        .filter_map(|s| s.w_oro_proxy)
        .fold(None, |acc: Option<f64>, v| Some(acc.map_or(v, |a| a.max(v))));
    let w_oro_min = active
        .iter()
        .filter_map(|s| s.w_oro_proxy)
        .fold(None, |acc: Option<f64>, v| Some(acc.map_or(v, |a| a.min(v))));
    let w_oro_regime = match (w_oro_max, w_oro_min) {
        (Some(mx), _) if mx > 0.03 => Some("windward"),
        (_, Some(mn)) if mn < -0.03 => Some("leeward"),
        (Some(_), Some(_)) => Some("flat"),
        _ => None,
    };

    json!({
        "peak_mucape_j_kg": peak_mucape.map(round1),
        "min_cin_j_kg": min_cin.map(round1),
        "peak_tcwv_mm": peak_tcwv.map(round1),
        "dominant_wind_ms": dominant_wind_ms,
        "wind_dir_deg": wind_dir_deg,
        "w_oro_regime": w_oro_regime,
        "p90_local_peak_mm_hr": p90_local_max.map(round1),
    })
}

#[derive(Debug, Clone, Deserialize)]
struct SynopticFix {
    step_h: u32,
    lat: f64,
    lon: f64,
    #[serde(default)]
    min_mslp_hpa: Option<f64>,
    #[serde(default)]
    max_wind_kmh: Option<f64>,
    #[serde(default)]
    peak_ivt_kg_m_s: Option<f64>,
}

#[derive(Debug, Clone, Deserialize)]
struct SynopticVortex {
    track_id: String,
    #[serde(default)]
    intensity_class: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    agency: Option<String>,
    #[serde(default)]
    official_wind_kmh: Option<f64>,
    #[serde(default)]
    formation_chance: Option<String>,
    #[serde(default)]
    peak_wind_kmh: Option<f64>,
    #[serde(default)]
    min_mslp_hpa: Option<f64>,
    #[serde(default)]
    peak_ivt_kg_m_s: Option<f64>,
    #[serde(default)]
    fixes: Vec<SynopticFix>,
}

#[derive(Debug, Clone, Deserialize)]
struct MoistureZone {
    lat: f64,
    lon: f64,
    step_h: u32,
    #[serde(default)]
    mfc_mm_day: Option<f64>,
    #[serde(default)]
    ivt_kg_m_s: Option<f64>,
    #[serde(default)]
    ivt_dir_deg: Option<f64>,
}

#[derive(Debug, Clone, Deserialize)]
struct SynopticFile {
    #[serde(default)]
    run_utc: Option<String>,
    #[serde(default)]
    agencies_updated_utc: Option<String>,
    #[serde(default)]
    vortices: Vec<SynopticVortex>,
    #[serde(default)]
    moisture_zones: Vec<MoistureZone>,
}

type SynopticCacheSlot = Option<(PathBuf, u64, u32, Arc<LoadedFile<SynopticFile>>)>;

fn load_synoptic_cached(wdir: &Path) -> Option<Arc<LoadedFile<SynopticFile>>> {
    static CACHE: OnceLock<Mutex<SynopticCacheSlot>> = OnceLock::new();
    let path = wdir.join("synoptic.json");
    if !path.is_file() {
        return None;
    }
    let (mtime_utc, mtime_epoch_s, (ms, mns)) = file_mtime_info(&path);
    let slot = CACHE.get_or_init(|| Mutex::new(None));
    {
        let guard = slot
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
    let data: SynopticFile = serde_json::from_slice(&raw).ok()?;
    let loaded = Arc::new(LoadedFile {
        data,
        mtime_utc,
        mtime_epoch_s,
    });
    let mut guard = slot
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    *guard = Some((path, ms, mns, Arc::clone(&loaded)));
    Some(loaded)
}

fn vortex_class_rank(cls: &str) -> u8 {
    match cls.to_ascii_lowercase().as_str() {
        "cyclone" => 3,
        "depression" => 2,
        "low" => 1,
        _ => 0,
    }
}

fn vortex_advisory_radius_km(cls: &str) -> f64 {
    match cls.to_ascii_lowercase().as_str() {
        "cyclone" => 1500.0,
        "depression" => 800.0,
        "low" => 500.0,
        _ => 400.0,
    }
}

fn compass_8(deg: f64) -> &'static str {
    let idx = ((deg.rem_euclid(360.0) + 22.5) / 45.0).floor() as usize % 8;
    ["N", "NE", "E", "SE", "S", "SW", "W", "NW"][idx]
}

struct VortexEval {
    summary: Value,
    class_rank: u8,
    closest_km: f64,
    driver_line: String,
}

fn evaluate_vortex_for_point(
    v: &SynopticVortex,
    run_secs: i64,
    server_secs: i64,
    lat: f64,
    lon: f64,
    horizon_h: f64,
    include_waypoints: bool,
) -> Option<VortexEval> {
    let active: Vec<(&SynopticFix, f64, f64)> = v
        .fixes
        .iter()
        .filter_map(|f| {
            let valid_secs = run_secs + i64::from(f.step_h) * 3600;
            let lead_h = (valid_secs - server_secs) as f64 / 3600.0;
            if lead_h < -6.0 || lead_h > horizon_h {
                return None;
            }
            let dist = haversine_km(lat, lon, f.lat, f.lon);
            Some((f, lead_h, dist))
        })
        .collect();
    if active.is_empty() {
        return None;
    }

    let (cur_fix, cur_lead_h, cur_dist) = *active
        .iter()
        .min_by(|a, b| a.1.abs().total_cmp(&b.1.abs()))?;
    let (closest_fix, closest_lead_h, closest_dist) = *active
        .iter()
        .min_by(|a, b| a.2.total_cmp(&b.2))?;
    let (first_fix, _, _) = *active.first()?;
    let (last_fix, _, last_dist) = *active.last()?;

    let cur_bearing = initial_bearing_deg(lat, lon, cur_fix.lat, cur_fix.lon).round();
    let total_disp_km = haversine_km(first_fix.lat, first_fix.lon, last_fix.lat, last_fix.lon);
    let motion = if closest_lead_h > cur_lead_h + 6.0 && (cur_dist - closest_dist) >= 50.0 {
        "approaching"
    } else if (last_dist - cur_dist) >= 80.0 && closest_lead_h <= cur_lead_h + 6.0 {
        "receding"
    } else if total_disp_km < 150.0 {
        "quasi_stationary"
    } else {
        "passing"
    };

    let intensity_trend = match (first_fix.min_mslp_hpa, last_fix.min_mslp_hpa) {
        (Some(p0), Some(p1)) if p1 - p0 <= -3.0 => "deepening",
        (Some(p0), Some(p1)) if p1 - p0 >= 3.0 => "filling",
        _ => "steady",
    };

    let regime = if cur_fix.lat.abs() <= 23.5 {
        "tropical"
    } else {
        "extratropical"
    };
    let min_mslp = active
        .iter()
        .filter_map(|(f, _, _)| f.min_mslp_hpa)
        .fold(v.min_mslp_hpa, |acc, x| Some(acc.map_or(x, |a| a.min(x))));
    let peak_wind = active
        .iter()
        .filter_map(|(f, _, _)| f.max_wind_kmh)
        .fold(v.peak_wind_kmh, |acc, x| Some(acc.map_or(x, |a| a.max(x))));
    let peak_ivt = active
        .iter()
        .filter_map(|(f, _, _)| f.peak_ivt_kg_m_s)
        .fold(v.peak_ivt_kg_m_s, |acc, x| Some(acc.map_or(x, |a| a.max(x))));

    let closest_utc = format_utc_rfc3339(run_secs + i64::from(closest_fix.step_h) * 3600);
    let mut obj = Map::new();
    obj.insert("track_id".to_owned(), json!(v.track_id));
    if let Some(ref nm) = v.name {
        obj.insert("name".to_owned(), json!(nm));
    }
    if let Some(ref ag) = v.agency {
        obj.insert("agency".to_owned(), json!(ag));
    }
    if let Some(ow) = v.official_wind_kmh {
        obj.insert("official_wind_kmh".to_owned(), json!(round1(ow)));
    }
    if let Some(ref fc) = v.formation_chance {
        obj.insert("formation_chance".to_owned(), json!(fc));
    }
    obj.insert("intensity_class".to_owned(), json!(v.intensity_class));
    obj.insert("regime".to_owned(), json!(regime));
    obj.insert("current_lat".to_owned(), json!(round2(cur_fix.lat)));
    obj.insert("current_lon".to_owned(), json!(round2(cur_fix.lon)));
    obj.insert("current_distance_km".to_owned(), json!(round1(cur_dist)));
    obj.insert("current_bearing_deg".to_owned(), json!(cur_bearing));
    obj.insert("closest_approach_km".to_owned(), json!(round1(closest_dist)));
    obj.insert("closest_approach_utc".to_owned(), json!(closest_utc));
    obj.insert("closest_approach_lead_h".to_owned(), json!(round1(closest_lead_h)));
    obj.insert("motion".to_owned(), json!(motion));
    obj.insert("min_mslp_hpa".to_owned(), json!(min_mslp.map(round1)));
    obj.insert("peak_wind_kmh".to_owned(), json!(peak_wind.map(round1)));
    obj.insert("intensity_trend".to_owned(), json!(intensity_trend));
    obj.insert("peak_ivt_kg_m_s".to_owned(), json!(peak_ivt.map(round1)));

    if include_waypoints {
        let mut seen_steps = BTreeSet::new();
        let mut waypoints = Vec::new();
        for &(f, lh, _) in &active {
            let is_boundary = f.step_h == first_fix.step_h
                || f.step_h == last_fix.step_h
                || f.step_h == closest_fix.step_h
                || f.step_h % 24 == 0;
            if is_boundary && seen_steps.insert(f.step_h) {
                waypoints.push(json!({
                    "valid_utc": format_utc_rfc3339(run_secs + i64::from(f.step_h) * 3600),
                    "lead_h": round1(lh),
                    "lat": round2(f.lat),
                    "lon": round2(f.lon),
                    "min_mslp_hpa": f.min_mslp_hpa.map(round1),
                    "max_wind_kmh": f.max_wind_kmh.map(round1),
                }));
            }
        }
        obj.insert("waypoints".to_owned(), Value::Array(waypoints));
    }

    let name_tag = match (&v.name, &v.agency) {
        (Some(n), Some(a)) => format!(" {n} ({a})"),
        (Some(n), None) => format!(" {n}"),
        _ => String::new(),
    };
    let wind_tag = v
        .official_wind_kmh
        .or(peak_wind)
        .map(|w| format!(", {:.0} km/h", w))
        .unwrap_or_default();
    let mslp_str = min_mslp
        .map(|p| format!(", min {:.0} hPa", p))
        .unwrap_or_default();
    let driver_line = format!(
        "synoptic {regime} {}{name_tag} {:.0} km {} ({motion}{wind_tag}{mslp_str})",
        v.intensity_class,
        cur_dist,
        compass_8(cur_bearing),
    );

    Some(VortexEval {
        summary: Value::Object(obj),
        class_rank: vortex_class_rank(&v.intensity_class),
        closest_km: closest_dist,
        driver_line,
    })
}

fn summarize_synoptic_context(
    syn: &LoadedFile<SynopticFile>,
    lat: f64,
    lon: f64,
    server_secs: i64,
) -> (Value, Option<String>) {
    let run_secs = syn
        .data
        .run_utc
        .as_deref()
        .and_then(parse_utc_rfc3339_secs)
        .or(syn.mtime_epoch_s)
        .unwrap_or(server_secs);

    let mut matched: Vec<VortexEval> = syn
        .data
        .vortices
        .iter()
        .filter_map(|v| {
            let max_r = vortex_advisory_radius_km(&v.intensity_class);
            let eval = evaluate_vortex_for_point(v, run_secs, server_secs, lat, lon, 72.0, false)?;
            (eval.closest_km <= max_r).then_some(eval)
        })
        .collect();
    matched.sort_by(|a, b| {
        b.class_rank
            .cmp(&a.class_rank)
            .then_with(|| a.closest_km.total_cmp(&b.closest_km))
    });
    matched.truncate(2);

    let best_mz = syn
        .data
        .moisture_zones
        .iter()
        .filter_map(|mz| {
            let valid_secs = run_secs + i64::from(mz.step_h) * 3600;
            let lead_h = (valid_secs - server_secs) as f64 / 3600.0;
            if !(-6.0..=48.0).contains(&lead_h) {
                return None;
            }
            let dist = haversine_km(lat, lon, mz.lat, mz.lon);
            if dist > 350.0 {
                return None;
            }
            let ivt = mz.ivt_kg_m_s.unwrap_or(0.0);
            let mfc = mz.mfc_mm_day.unwrap_or(0.0);
            if ivt < 400.0 && mfc < 30.0 {
                return None;
            }
            Some((ivt, mfc, mz.ivt_dir_deg, lead_h, dist))
        })
        .max_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.total_cmp(&b.1)));

    if matched.is_empty() && best_mz.is_none() {
        return (Value::Null, None);
    }

    let driver = matched
        .first()
        .map(|m| m.driver_line.clone())
        .or_else(|| {
            best_mz.map(|(ivt, mfc, _, lh, d)| {
                format!(
                    "moisture corridor {:.0} km away (IVT {:.0} kg/m/s, MFC {:.0} mm/day at +{:.0}h)",
                    d, ivt, mfc, lh.max(0.0)
                )
            })
        });

    let vortices_val: Vec<Value> = matched.into_iter().map(|m| m.summary).collect();
    let mz_val = best_mz.map(|(ivt, mfc, dir, lh, dist)| {
        json!({
            "peak_ivt_kg_m_s": round1(ivt),
            "ivt_dir_deg": dir.map(f64::round),
            "peak_mfc_mm_day": round1(mfc),
            "peak_lead_h": round1(lh),
            "distance_km": round1(dist),
        })
    });

    (
        json!({
            "nearby_vortices": vortices_val,
            "moisture_corridor": mz_val,
        }),
        driver,
    )
}

#[derive(Debug, Clone)]
struct NormalizedShelter {
    name: String,
    region: Option<String>,
    district: Option<String>,
    lat: f64,
    lon: f64,
    occupants: u64,
    families: u64,
    capacity_pct: Option<f64>,
    hazard: Option<String>,
}

struct SheltersLoaded {
    fetched_utc: Option<String>,
    last_changed_utc: Option<String>,
    shelters: Vec<NormalizedShelter>,
}

fn value_as_f64(v: &Value) -> Option<f64> {
    if let Some(n) = v.as_f64() {
        return n.is_finite().then_some(n);
    }
    v.as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .and_then(|s| s.parse::<f64>().ok())
        .filter(|n| n.is_finite())
}

fn value_as_u64(v: &Value) -> Option<u64> {
    if let Some(n) = v.as_u64() {
        return Some(n);
    }
    if let Some(f) = v.as_f64()
        && f.is_finite()
        && f >= 0.0
    {
        return Some(f.round() as u64);
    }
    v.as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .and_then(|s| s.parse::<u64>().ok())
}

fn value_as_nonempty_str(v: &Value) -> Option<String> {
    v.as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn load_shelters_live(dir: &Path) -> Option<LoadedFile<SheltersLoaded>> {
    let loaded = load_json_file::<Value>(dir, "shelters-live.json")?;
    let fetched_utc = loaded
        .data
        .get("last_checked_utc")
        .or_else(|| loaded.data.get("fetched_utc"))
        .or_else(|| loaded.data.get("updated_utc"))
        .and_then(value_as_nonempty_str);
    let last_changed_utc = loaded
        .data
        .get("last_changed_utc")
        .and_then(value_as_nonempty_str);
    let mut shelters = Vec::new();
    if let Some(arr) = loaded.data.get("points").and_then(|v| v.as_array()) {
        for item in arr {
            let lat = item
                .get("lat")
                .or_else(|| item.get("latti"))
                .and_then(value_as_f64);
            let lon = item
                .get("lon")
                .or_else(|| item.get("longi"))
                .and_then(value_as_f64);
            let (Some(lat), Some(lon)) = (lat, lon) else {
                continue;
            };
            let name = item
                .get("name")
                .or_else(|| item.get("nama"))
                .and_then(value_as_nonempty_str)
                .unwrap_or_else(|| "Relief Center".to_owned());
            let region = item
                .get("region")
                .or_else(|| item.get("negeri"))
                .and_then(value_as_nonempty_str);
            let district = item
                .get("district")
                .or_else(|| item.get("daerah"))
                .and_then(value_as_nonempty_str);
            let occupants = item
                .get("occupants")
                .or_else(|| item.get("mangsa"))
                .and_then(value_as_u64)
                .unwrap_or(0);
            let families = item
                .get("families")
                .or_else(|| item.get("keluarga"))
                .and_then(value_as_u64)
                .unwrap_or(0);
            let capacity_pct = item
                .get("capacity_pct")
                .or_else(|| item.get("kapasiti"))
                .and_then(value_as_f64);
            let hazard = item
                .get("hazard")
                .or_else(|| item.get("bencana"))
                .and_then(value_as_nonempty_str);
            shelters.push(NormalizedShelter {
                name,
                region,
                district,
                lat,
                lon,
                occupants,
                families,
                capacity_pct,
                hazard,
            });
        }
    }
    Some(LoadedFile {
        data: SheltersLoaded {
            fetched_utc,
            last_changed_utc,
            shelters,
        },
        mtime_utc: loaded.mtime_utc,
        mtime_epoch_s: loaded.mtime_epoch_s,
    })
}

#[derive(Debug, Clone)]
struct NormalizedRiverStation {
    station_id: Option<String>,
    name: String,
    region: Option<String>,
    state_code: Option<String>,
    district: Option<String>,
    main_basin: Option<String>,
    river: Option<String>,
    lat: f64,
    lon: f64,
    kind: String,
    status: String,
    level_m: f64,
    normal_m: Option<f64>,
    alert_m: Option<f64>,
    warning_m: Option<f64>,
    danger_m: Option<f64>,
    trend: Option<String>,
    delta_1h_m: Option<f64>,
    delta_3h_m: Option<f64>,
    updated_utc: Option<String>,
}

struct WaterlevelsLoaded {
    fetched_utc: Option<String>,
    stations: Vec<NormalizedRiverStation>,
}

fn load_region_aliases(dir: &Path) -> HashMap<String, String> {
    let Some(caps) = load_json_file::<Value>(dir, "capabilities.json") else {
        return HashMap::new();
    };
    caps.data
        .get("region_aliases")
        .and_then(|v| v.as_object())
        .map(|obj| {
            obj.iter()
                .filter_map(|(k, v)| {
                    let val = v.as_str()?.trim();
                    if val.is_empty() {
                        return None;
                    }
                    Some((k.trim().to_ascii_uppercase(), val.to_owned()))
                })
                .collect()
        })
        .unwrap_or_default()
}

fn load_waterlevels_live(dir: &Path) -> Option<LoadedFile<WaterlevelsLoaded>> {
    if env_flag_enabled("ARUS_HIDE_LIVE_RV1") {
        return None;
    }
    let loaded = load_json_file::<Value>(dir, "waterlevels-live.json")?;
    let aliases = load_region_aliases(dir);
    let fetched_utc = loaded
        .data
        .get("fetched_utc")
        .or_else(|| loaded.data.get("updated_utc"))
        .and_then(value_as_nonempty_str);
    let mut stations = Vec::new();
    if let Some(arr) = loaded.data.get("stations").and_then(|v| v.as_array()) {
        for item in arr {
            let Some(lat) = item.get("lat").and_then(value_as_f64) else {
                continue;
            };
            let Some(lon) = item.get("lon").and_then(value_as_f64) else {
                continue;
            };
            let Some(level_m) = item.get("level_m").and_then(value_as_f64) else {
                continue;
            };
            let station_id = item
                .get("station_id")
                .or_else(|| item.get("code"))
                .or_else(|| item.get("id"))
                .and_then(|v| {
                    value_as_nonempty_str(v).or_else(|| v.as_i64().map(|n| n.to_string()))
                });
            let name = item
                .get("name")
                .and_then(value_as_nonempty_str)
                .unwrap_or_else(|| "Gauge".to_owned());
            let kind = item
                .get("kind")
                .and_then(value_as_nonempty_str)
                .map(|s| s.to_ascii_lowercase())
                .unwrap_or_else(|| "river".to_owned());
            let status = item
                .get("status")
                .and_then(value_as_nonempty_str)
                .map(|s| s.to_ascii_lowercase())
                .unwrap_or_else(|| "normal".to_owned());
            let raw_state = item.get("state").and_then(value_as_nonempty_str);
            let region = item
                .get("region")
                .and_then(value_as_nonempty_str)
                .or_else(|| {
                    raw_state.as_ref().map(|code| {
                        aliases
                            .get(&code.to_ascii_uppercase())
                            .cloned()
                            .unwrap_or_else(|| code.clone())
                    })
                });
            let main_basin = item
                .get("main_basin")
                .or_else(|| item.get("basin"))
                .and_then(value_as_nonempty_str);
            let river = item.get("river").and_then(value_as_nonempty_str);
            let updated_utc = item
                .get("updated_utc")
                .or_else(|| item.get("updated_myt"))
                .and_then(value_as_nonempty_str);
            stations.push(NormalizedRiverStation {
                station_id,
                name,
                region,
                state_code: raw_state,
                district: item.get("district").and_then(value_as_nonempty_str),
                main_basin,
                river,
                lat,
                lon,
                kind,
                status,
                level_m,
                normal_m: item.get("normal_m").and_then(value_as_f64),
                alert_m: item.get("alert_m").and_then(value_as_f64),
                warning_m: item.get("warning_m").and_then(value_as_f64),
                danger_m: item.get("danger_m").and_then(value_as_f64),
                trend: item.get("trend").and_then(value_as_nonempty_str),
                delta_1h_m: item.get("delta_1h_m").and_then(value_as_f64),
                delta_3h_m: item.get("delta_3h_m").and_then(value_as_f64),
                updated_utc,
            });
        }
    }
    Some(LoadedFile {
        data: WaterlevelsLoaded {
            fetched_utc,
            stations,
        },
        mtime_utc: loaded.mtime_utc,
        mtime_epoch_s: loaded.mtime_epoch_s,
    })
}

#[derive(Debug, Clone)]
struct RainObsPoint {
    lat: f64,
    lon: f64,
    rain_1h_mm: Option<f64>,
    rain_24h_mm: Option<f64>,
}

struct RainObsLoaded {
    fetched_utc: Option<String>,
    points: Vec<RainObsPoint>,
}

fn load_rain_obs_live(dir: &Path) -> Option<LoadedFile<RainObsLoaded>> {
    let loaded = load_json_file::<Value>(dir, "rain-obs-live.json")?;
    let fetched_utc = loaded
        .data
        .get("fetched_utc")
        .or_else(|| loaded.data.get("updated_utc"))
        .and_then(value_as_nonempty_str);
    let mut points = Vec::new();
    if let Some(arr) = loaded.data.get("points").and_then(|v| v.as_array()) {
        for item in arr {
            let Some(lat) = item.get("lat").and_then(value_as_f64) else {
                continue;
            };
            let Some(lon) = item.get("lon").and_then(value_as_f64) else {
                continue;
            };
            let rain_1h_mm = item
                .get("rain_1h_mm")
                .or_else(|| item.get("mm_hr"))
                .or_else(|| item.get("rate_mm_hr"))
                .and_then(value_as_f64);
            let rain_24h_mm = item
                .get("rain_24h_mm")
                .or_else(|| item.get("total_24h_mm"))
                .or_else(|| item.get("daily_mm"))
                .and_then(value_as_f64);
            points.push(RainObsPoint {
                lat,
                lon,
                rain_1h_mm,
                rain_24h_mm,
            });
        }
    }
    Some(LoadedFile {
        data: RainObsLoaded {
            fetched_utc,
            points,
        },
        mtime_utc: loaded.mtime_utc,
        mtime_epoch_s: loaded.mtime_epoch_s,
    })
}

fn load_live_basins_cached(dir: &Path, cache: &BasinGridCache) -> Vec<Arc<CachedBasinGrid>> {
    let live_dir = dir.join("live");
    let Ok(entries) = std::fs::read_dir(&live_dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if crate::context::validate_basin_id(&name).is_err() || !live_f1_basin_allowed(&name) {
            continue;
        }
        let grid_path = entry.path().join("grid.json");
        if !grid_path.is_file() || !entry.path().join("frames.bin").is_file() {
            continue;
        }
        let (mtime_utc, _, (ms, mns)) = file_mtime_info(&grid_path);
        let key = format!("{}#{ms}:{mns}", grid_path.display());
        if let Some(cached) = cache.get(&key) {
            out.push(cached);
            continue;
        }
        let Ok(raw) = std::fs::read(&grid_path) else {
            continue;
        };
        let Ok(val) = serde_json::from_slice::<Value>(&raw) else {
            continue;
        };
        let Some(m) = val.get("metadata") else {
            continue;
        };
        let (Some(cols), Some(rows)) = (
            m.get("cols")
                .and_then(|v| v.as_u64())
                .and_then(|v| usize::try_from(v).ok()),
            m.get("rows")
                .and_then(|v| v.as_u64())
                .and_then(|v| usize::try_from(v).ok()),
        ) else {
            continue;
        };
        let Some(barr) = m.get("wgs84_bounds").and_then(|v| v.as_array()) else {
            continue;
        };
        if barr.len() != 4 || cols == 0 || rows == 0 {
            continue;
        }
        let (Some(w), Some(s), Some(e), Some(n)) = (
            barr[0].as_f64(),
            barr[1].as_f64(),
            barr[2].as_f64(),
            barr[3].as_f64(),
        ) else {
            continue;
        };
        let depths: Vec<f32> = val
            .get("envelope")
            .and_then(|ev| ev.get("max_depth_m"))
            .and_then(|d| d.as_array())
            .map(|arr| {
                arr.iter()
                    .map(|v| v.as_f64().filter(|f| f.is_finite()).unwrap_or(0.0) as f32)
                    .collect()
            })
            .unwrap_or_default();
        if depths.len() < cols.saturating_mul(rows) {
            continue;
        }
        let grid = Arc::new(CachedBasinGrid {
            id: name,
            bounds: [w, s, e, n],
            cols,
            rows,
            max_depth_m: depths,
            mtime_utc,
        });
        cache.insert(key, Arc::clone(&grid));
        out.push(grid);
    }
    out.sort_by(|a, b| a.id.cmp(&b.id));
    out
}

fn sample_basin_depth(basins: &[Arc<CachedBasinGrid>], lat: f64, lon: f64) -> Option<(String, f64)> {
    for b in basins {
        let [w, s, e, n] = b.bounds;
        if lon < w || lon > e || lat < s || lat > n || e <= w || n <= s {
            continue;
        }
        let cf = (((lon - w) / (e - w)) * (b.cols - 1) as f64).clamp(0.0, (b.cols - 1) as f64);
        let rf = (((n - lat) / (n - s)) * (b.rows - 1) as f64).clamp(0.0, (b.rows - 1) as f64);
        let c0 = cf.floor() as usize;
        let c1 = (c0 + 1).min(b.cols - 1);
        let r0 = rf.floor() as usize;
        let r1 = (r0 + 1).min(b.rows - 1);
        let tx = cf - c0 as f64;
        let ty = rf - r0 as f64;
        let d00 = f64::from(b.max_depth_m[r0 * b.cols + c0]);
        let d10 = f64::from(b.max_depth_m[r0 * b.cols + c1]);
        let d01 = f64::from(b.max_depth_m[r1 * b.cols + c0]);
        let d11 = f64::from(b.max_depth_m[r1 * b.cols + c1]);
        let depth = d00 * (1.0 - tx) * (1.0 - ty)
            + d10 * tx * (1.0 - ty)
            + d01 * (1.0 - tx) * ty
            + d11 * tx * ty;
        return Some((b.id.clone(), depth.max(0.0)));
    }
    None
}

// ============================================================================
// Weather / Radar / Thermo / Elevation sampling
// ============================================================================

#[derive(Debug, Deserialize)]
struct GlobalMeta {
    run_utc: String,
    #[serde(default)]
    updated_utc: Option<String>,
    #[serde(default)]
    next_expected_update_utc: Option<String>,
    #[serde(default)]
    nowcast_issued_utc: Option<String>,
    #[serde(default = "default_wind_range")]
    u_range_ms: [f32; 2],
    #[serde(default = "default_wind_range")]
    v_range_ms: [f32; 2],
    #[serde(default = "default_tp3h_max")]
    tp3h_max_mm: f32,
    #[serde(default)]
    steps_h: Vec<u32>,
}

const fn default_wind_range() -> [f32; 2] {
    [-30.0, 30.0]
}
const fn default_tp3h_max() -> f32 {
    120.0
}

#[derive(Debug, Clone)]
struct SampledStep {
    valid_secs: i64,
    lead_h: f64,
    source: &'static str,
    rain_mm_hr: f64,
    p90_mm_hr: Option<f64>,
    wind_speed_ms: Option<f64>,
    wind_dir_deg: Option<f64>,
    mucape_j_kg: Option<f64>,
    tcwv_mm: Option<f64>,
    cin_j_kg: Option<f64>,
    convective_potential: Option<&'static str>,
    w_oro_proxy: Option<f64>,
}

fn bilinear_global_channel(frame: &DecodedWeatherFrame, lat: f64, lon: f64, ch_idx: usize) -> Option<f64> {
    if frame.width < 2 || frame.height < 2 || ch_idx >= frame.channels {
        return None;
    }
    let lon_w = ((lon + 180.0).rem_euclid(360.0)) / 360.0 * frame.width as f64;
    let lat_n = ((90.0 - lat.clamp(-90.0, 90.0)) / 180.0) * (frame.height - 1) as f64;
    let c0 = (lon_w.floor() as usize) % frame.width;
    let c1 = (c0 + 1) % frame.width;
    let r0 = (lat_n.floor() as usize).min(frame.height - 1);
    let r1 = (r0 + 1).min(frame.height - 1);
    let tx = lon_w - lon_w.floor();
    let ty = lat_n - lat_n.floor();
    let read = |r: usize, c: usize| -> f64 {
        let idx = (r * frame.width + c) * frame.channels + ch_idx;
        f64::from(*frame.rgba.get(idx).unwrap_or(&0))
    };
    let v00 = read(r0, c0);
    let v10 = read(r0, c1);
    let v01 = read(r1, c0);
    let v11 = read(r1, c1);
    Some(
        v00 * (1.0 - tx) * (1.0 - ty)
            + v10 * tx * (1.0 - ty)
            + v01 * (1.0 - tx) * ty
            + v11 * tx * ty,
    )
}

fn sample_elevation_and_grad(dir: &Path, lat: f64, lon: f64) -> (Option<f64>, Option<(f64, f64)>) {
    let Some(loaded) = load_json_file::<HashMap<String, f64>>(dir, "fabdem-0p25-elev.json") else {
        return (None, None);
    };
    let cell_c = |coord: f64| -> f64 { (coord * 4.0).floor() / 4.0 + 0.125 };
    let lat_c = cell_c(lat);
    let lon_c = cell_c(lon);
    let key = |la: f64, lo: f64| format!("{la:.3},{lo:.3}");
    let elev = loaded.data.get(&key(lat_c, lon_c)).copied();
    let Some(e0) = elev else {
        return (None, None);
    };
    let e_e = loaded.data.get(&key(lat_c, lon_c + 0.25)).copied().unwrap_or(e0);
    let e_w = loaded.data.get(&key(lat_c, lon_c - 0.25)).copied().unwrap_or(e0);
    let e_n = loaded.data.get(&key(lat_c + 0.25, lon_c)).copied().unwrap_or(e0);
    let e_s = loaded.data.get(&key(lat_c - 0.25, lon_c)).copied().unwrap_or(e0);
    let dy_m = 0.5 * 111_320.0;
    let dx_m = (0.5 * 111_320.0 * lat_c.to_radians().cos()).max(1_000.0);
    let dz_dx = (e_e - e_w) / dx_m;
    let dz_dy = (e_n - e_s) / dy_m;
    (Some(e0), Some((dz_dx, dz_dy)))
}

struct RadarSampleResult {
    issued_utc: Option<String>,
    mtime_utc: Option<String>,
    mtime_epoch_s: Option<i64>,
    in_domain: bool,
    steps: Vec<SampledStep>,
}

fn sample_radar_domain(
    rdir: &Path,
    cache: &WeatherPointCache,
    lat: f64,
    lon: f64,
    server_secs: i64,
) -> Option<RadarSampleResult> {
    let meta_path = rdir.join("meta.json");
    if !meta_path.is_file() {
        return None;
    }
    let (mtime_utc, mtime_epoch_s, _) = file_mtime_info(&meta_path);
    let raw = std::fs::read(&meta_path).ok()?;
    let meta: Value = serde_json::from_slice(&raw).ok()?;
    let issued_utc = meta.get("issued_utc").and_then(value_as_nonempty_str);
    let base_secs = issued_utc
        .as_deref()
        .and_then(parse_utc_rfc3339_secs)
        .or(mtime_epoch_s)
        .unwrap_or(server_secs);
    let bounds = meta.get("bounds").and_then(|v| v.as_array()).and_then(|a| {
        if a.len() == 4 {
            Some([
                a[0].as_f64()?,
                a[1].as_f64()?,
                a[2].as_f64()?,
                a[3].as_f64()?,
            ])
        } else {
            None
        }
    });
    let max_mm = meta
        .get("max_mm_hr")
        .and_then(|v| v.as_f64())
        .unwrap_or(60.0);
    let in_domain = bounds.is_some_and(|[bw, bs, be, bn]| {
        lon >= bw && lon <= be && lat >= bs && lat <= bn && be > bw && bn > bs
    });
    let mut steps = Vec::new();
    if in_domain && let Some([bw, bs, be, bn]) = bounds {
        let step_list = meta
            .get("steps_min")
            .or_else(|| meta.get("steps"))
            .and_then(|v| v.as_array());
        if let Some(arr) = step_list {
            for sv in arr {
                let Some(sm) = sv.as_i64() else {
                    continue;
                };
                if !(0..=360).contains(&sm) || sm % 60 != 0 {
                    continue;
                }
                let p = rdir.join(format!("step_{sm}.png"));
                let Some(frame) = decode_png_cached(cache, &p) else {
                    continue;
                };
                if frame.width < 2 || frame.height < 2 {
                    continue;
                }
                let cf = (((lon - bw) / (be - bw)) * frame.width as f64 - 0.5)
                    .clamp(0.0, (frame.width - 1) as f64);
                let rf = (((bn - lat) / (bn - bs)) * frame.height as f64 - 0.5)
                    .clamp(0.0, (frame.height - 1) as f64);
                let c0 = cf.floor() as usize;
                let c1 = (c0 + 1).min(frame.width - 1);
                let r0 = rf.floor() as usize;
                let r1 = (r0 + 1).min(frame.height - 1);
                let tx = cf - c0 as f64;
                let ty = rf - r0 as f64;
                let ch = frame.channels;
                let read = |r: usize, c: usize| -> f64 {
                    f64::from(*frame.rgba.get((r * frame.width + c) * ch).unwrap_or(&0))
                };
                let b = read(r0, c0) * (1.0 - tx) * (1.0 - ty)
                    + read(r0, c1) * tx * (1.0 - ty)
                    + read(r1, c0) * (1.0 - tx) * ty
                    + read(r1, c1) * tx * ty;
                let f = b / 255.0;
                let mm_hr = f * f * max_mm;
                let source = if sm <= 180 {
                    "radar-nowcast"
                } else {
                    "radar-nwp-blend"
                };
                let valid_secs = base_secs + sm * 60;
                steps.push(SampledStep {
                    valid_secs,
                    lead_h: (valid_secs - server_secs) as f64 / 3600.0,
                    source,
                    rain_mm_hr: mm_hr,
                    p90_mm_hr: None,
                    wind_speed_ms: None,
                    wind_dir_deg: None,
                    mucape_j_kg: None,
                    tcwv_mm: None,
                    cin_j_kg: None,
                    convective_potential: None,
                    w_oro_proxy: None,
                });
            }
        }
    }
    Some(RadarSampleResult {
        issued_utc,
        mtime_utc,
        mtime_epoch_s,
        in_domain,
        steps,
    })
}

struct GlobalNwpSampleResult {
    freshness_utc: String,
    run_utc: String,
    next_expected_update_utc: Option<String>,
    mtime_utc: Option<String>,
    mtime_epoch_s: Option<i64>,
    steps: Vec<SampledStep>,
}

fn find_step_file(wdir: &Path, prefix: &str, step_h: u32) -> Option<PathBuf> {
    let padded = wdir.join(format!("{prefix}_{step_h:03}.png"));
    if padded.is_file() {
        return Some(padded);
    }
    let plain = wdir.join(format!("{prefix}_{step_h}.png"));
    if plain.is_file() {
        return Some(plain);
    }
    None
}

fn sample_global_nwp(
    wdir: &Path,
    cache: &WeatherPointCache,
    lat: f64,
    lon: f64,
    max_horizon_h: u32,
    grad: Option<(f64, f64)>,
    server_secs: i64,
) -> Option<GlobalNwpSampleResult> {
    let meta_path = wdir.join("meta.json");
    if !meta_path.is_file() {
        return None;
    }
    let (mtime_utc, mtime_epoch_s, _) = file_mtime_info(&meta_path);
    let raw = std::fs::read(&meta_path).ok()?;
    let meta: GlobalMeta = serde_json::from_slice(&raw).ok()?;
    let run_secs = parse_utc_rfc3339_secs(&meta.run_utc)
        .or(mtime_epoch_s)
        .unwrap_or(server_secs);
    let mut steps = Vec::new();
    for &step_h in &meta.steps_h {
        let valid_secs = run_secs + i64::from(step_h) * 3600;
        let lead_h = (valid_secs - server_secs) as f64 / 3600.0;
        if lead_h < -3.0 || lead_h > f64::from(max_horizon_h) + 3.0 {
            continue;
        }
        let Some(step_path) = find_step_file(wdir, "step", step_h) else {
            continue;
        };
        let Some(frame) = decode_png_cached(cache, &step_path) else {
            continue;
        };
        let (Some(r_val), Some(g_val), Some(b_val)) = (
            bilinear_global_channel(&frame, lat, lon, 0),
            bilinear_global_channel(&frame, lat, lon, 1),
            bilinear_global_channel(&frame, lat, lon, 2),
        ) else {
            continue;
        };
        let u = f64::from(meta.u_range_ms[0])
            + (r_val / 255.0) * f64::from(meta.u_range_ms[1] - meta.u_range_ms[0]);
        let v = f64::from(meta.v_range_ms[0])
            + (g_val / 255.0) * f64::from(meta.v_range_ms[1] - meta.v_range_ms[0]);
        let bf = b_val / 255.0;
        let tp3h = bf * bf * f64::from(meta.tp3h_max_mm);
        let rain_mm_hr = tp3h / 3.0;
        let wind_speed_ms = u.hypot(v);
        let wind_dir_deg = (-u).atan2(-v).to_degrees().rem_euclid(360.0);

        let p90_mm_hr = find_step_file(wdir, "p90", step_h)
            .and_then(|p| decode_png_cached(cache, &p))
            .and_then(|pf| bilinear_global_channel(&pf, lat, lon, 0))
            .map(|bv| {
                let f = bv / 255.0;
                f * f * (f64::from(meta.tp3h_max_mm) / 3.0)
            });

        // Snap thermo_NNN.png lookup to 3-hourly boundary ((step_h / 3) * 3) for hourly NWP steps
        let thermo_step_h = (step_h / 3) * 3;
        let (mucape, tcwv, cin, conv) = if let Some(tp) = find_step_file(wdir, "thermo", thermo_step_h)
            .or_else(|| find_step_file(wdir, "thermo", step_h))
            && let Some(tf) = decode_png_cached(cache, &tp)
            && let (Some(tr), Some(tg), Some(tb)) = (
                bilinear_global_channel(&tf, lat, lon, 0),
                bilinear_global_channel(&tf, lat, lon, 1),
                bilinear_global_channel(&tf, lat, lon, 2),
            ) {
            let mc = (tr / 255.0).powi(2) * 5000.0;
            let tw = (tg / 255.0) * 80.0;
            let ci = (tb / 255.0).powi(2) * 300.0;
            (Some(mc), Some(tw), Some(ci), Some(convective_band(mc, tw, ci)))
        } else {
            (None, None, None, None)
        };

        let w_oro_proxy = grad.map(|(dz_dx, dz_dy)| u * dz_dx + v * dz_dy);

        steps.push(SampledStep {
            valid_secs,
            lead_h,
            source: "global-nwp",
            rain_mm_hr,
            p90_mm_hr,
            wind_speed_ms: Some(wind_speed_ms),
            wind_dir_deg: Some(wind_dir_deg),
            mucape_j_kg: mucape,
            tcwv_mm: tcwv,
            cin_j_kg: cin,
            convective_potential: conv,
            w_oro_proxy,
        });
    }
    let freshness_utc = meta
        .updated_utc
        .clone()
        .or_else(|| meta.nowcast_issued_utc.clone())
        .or_else(|| mtime_utc.clone())
        .unwrap_or_else(|| meta.run_utc.clone());
    Some(GlobalNwpSampleResult {
        freshness_utc,
        run_utc: meta.run_utc,
        next_expected_update_utc: meta.next_expected_update_utc,
        mtime_utc,
        mtime_epoch_s,
        steps,
    })
}

// ============================================================================
// Tool Dispatcher & Implementations
// ============================================================================

fn execute_tool(
    state: &ApiState,
    name: &str,
    args: Value,
    client_ip: IpAddr,
) -> Result<Value, String> {
    match name {
        "get_system_status" => tool_get_system_status(state),
        "get_site_verdict" => tool_get_site_verdict(state, args),
        "list_active_alerts" => tool_list_active_alerts(state, args),
        "get_river_status" => tool_get_river_status(state, args),
        "get_storm_outlook" => tool_get_storm_outlook(state, args),
        "list_relief_centers" => tool_list_relief_centers(state, args),
        "get_area_briefing" => tool_get_area_briefing(state, args),
        "build_map_link" => tool_build_map_link(state, args),
        "list_storm_systems" => tool_list_storm_systems(state, args),
        "trace_downstream" => tool_trace_downstream(state, args),
        "list_feedback" => tool_list_feedback(state, args),
        "submit_feedback" => tool_submit_feedback(state, args, client_ip),
        _ => Err(format!("unknown tool '{name}'")),
    }
}

fn is_river_stage_forecast_verified(dir: Option<&Path>) -> bool {
    let Some(d) = dir else {
        return false;
    };
    let Some(caps) = load_json_file::<Value>(d, "capabilities.json") else {
        return false;
    };
    caps.data
        .get("subsystems")
        .and_then(|v| v.as_array())
        .into_iter()
        .flatten()
        .any(|s| {
            s.get("id").and_then(|v| v.as_str()) == Some("river_stage_forecast")
                && s.get("status").and_then(|v| v.as_str()) == Some("verified")
        })
}

fn bbox_from_points(pts: &[(f64, f64)]) -> Option<[f64; 4]> {
    let &(first_lat, first_lon) = pts.first()?;
    let (mut min_lon, mut min_lat, mut max_lon, mut max_lat) =
        (first_lon, first_lat, first_lon, first_lat);
    for &(lat, lon) in pts.iter().skip(1) {
        min_lon = min_lon.min(lon);
        max_lon = max_lon.max(lon);
        min_lat = min_lat.min(lat);
        max_lat = max_lat.max(lat);
    }
    Some([round2(min_lon), round2(min_lat), round2(max_lon), round2(max_lat)])
}

fn tool_get_system_status(state: &ApiState) -> Result<Value, String> {
    let server_secs = now_epoch_secs();
    let mut meta = MetaBuilder::new(server_secs);
    let dir = state.context_dir.as_deref();

    let cap_overrides: HashMap<String, Value> = dir
        .and_then(|d| load_json_file::<Value>(d, "capabilities.json"))
        .and_then(|c| {
            c.data
                .get("subsystems")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|item| {
                            let id = item.get("id").and_then(|v| v.as_str())?;
                            Some((id.to_owned(), item.clone()))
                        })
                        .collect()
                })
        })
        .unwrap_or_default();

    let mut active_regions: BTreeSet<String> = BTreeSet::new();
    let mut coverage_bbox = Map::new();

    // Radar
    let radar_dir = resolve_weather_regional_dir(state);
    let (radar_ok, radar_issued, radar_mtime, radar_age, radar_freshness, radar_stale) =
        if let Some(ref rd) = radar_dir
            && let Some(loaded) = load_json_file::<Value>(rd, "meta.json")
        {
            let issued = loaded.data.get("issued_utc").and_then(value_as_nonempty_str);
            meta.record_source(
                "radar-2km",
                issued.as_deref(),
                loaded.mtime_utc.as_deref(),
                loaded.mtime_epoch_s,
                STALE_OBS_CADENCE_MIN,
                STALE_OBS_MIN,
            );
            if let Some(b) = loaded.data.get("bounds").and_then(|v| v.as_array())
                && b.len() == 4
            {
                coverage_bbox.insert("radar".to_owned(), Value::Array(b.clone()));
            }
            let eff = issued
                .as_deref()
                .and_then(parse_utc_rfc3339_secs)
                .or(loaded.mtime_epoch_s);
            let age = eff.map(|s| ((server_secs - s) / 60).max(0));
            let fr = classify_freshness(age, STALE_OBS_CADENCE_MIN, STALE_OBS_MIN);
            (
                true,
                issued.or_else(|| loaded.mtime_utc.clone()),
                loaded.mtime_utc,
                age,
                fr,
                fr == "delayed",
            )
        } else {
            meta.record_missing("radar-2km");
            (false, None, None, None, "unavailable", false)
        };

    // Global NWP + Thermo
    let global_dir = resolve_weather_global_dir(state);
    let nwp_cadence = cap_overrides
        .get("global_qpf")
        .and_then(|v| v.get("expected_cadence_min"))
        .and_then(|v| v.as_i64())
        .filter(|&v| v > 0)
        .unwrap_or(STALE_NWP_CADENCE_MIN);
    let nwp_delayed = (nwp_cadence * 2).max(STALE_NWP_MIN);
    let (
        nwp_ok,
        nwp_issued,
        nwp_run_utc,
        nwp_next_update,
        nwp_mtime,
        nwp_age,
        nwp_freshness,
        nwp_stale,
        thermo_ok,
    ) = if let Some(ref wd) = global_dir
        && let Some(loaded) = load_json_file::<Value>(wd, "meta.json")
    {
        let run_utc = loaded.data.get("run_utc").and_then(value_as_nonempty_str);
        let next_update = loaded
            .data
            .get("next_expected_update_utc")
            .and_then(value_as_nonempty_str);
        let issued = loaded
            .data
            .get("updated_utc")
            .and_then(value_as_nonempty_str)
            .or_else(|| {
                loaded
                    .data
                    .get("nowcast_issued_utc")
                    .and_then(value_as_nonempty_str)
            })
            .or_else(|| loaded.mtime_utc.clone())
            .or_else(|| run_utc.clone());
        meta.record_source(
            "weather-global",
            issued.as_deref(),
            loaded.mtime_utc.as_deref(),
            loaded.mtime_epoch_s,
            nwp_cadence,
            nwp_delayed,
        );
        meta.enrich_source_extras(
            "weather-global",
            None,
            run_utc.as_deref(),
            next_update.as_deref(),
        );
        let eff = issued
            .as_deref()
            .and_then(parse_utc_rfc3339_secs)
            .or(loaded.mtime_epoch_s);
        let age = eff.map(|s| ((server_secs - s) / 60).max(0));
        let mut fr = classify_freshness(age, nwp_cadence, nwp_delayed);
        if fr == "delayed"
            && let Some(ne_secs) = next_update.as_deref().and_then(parse_utc_rfc3339_secs)
            && server_secs <= ne_secs
        {
            fr = "awaiting_next_cycle";
        }
        let has_thermo = find_step_file(wd, "thermo", 0).is_some()
            || find_step_file(wd, "thermo", 3).is_some();
        (
            true,
            issued.or_else(|| loaded.mtime_utc.clone()),
            run_utc,
            next_update,
            loaded.mtime_utc,
            age,
            fr,
            fr == "delayed",
            has_thermo,
        )
    } else {
        meta.record_missing("weather-global");
        (false, None, None, None, None, None, "unavailable", false, false)
    };

    // Alerts
    let (alerts_ok, alerts_issued, alerts_mtime, alerts_age, alerts_freshness, alerts_stale) =
        if let Some(d) = dir
            && let Some(loaded) = load_json_file::<AlertsLiveFile>(d, "alerts-live.json")
        {
            meta.record_source(
                "alerts-live",
                loaded.data.issued_utc.as_deref(),
                loaded.mtime_utc.as_deref(),
                loaded.mtime_epoch_s,
                STALE_OBS_CADENCE_MIN,
                STALE_OBS_MIN,
            );
            let mut pts = Vec::new();
            for f in &loaded.data.frames {
                for a in &f.alerts {
                    pts.push((a.lat, a.lon));
                    if let Some(ref lbl) = a.label
                        && !lbl.trim().is_empty()
                    {
                        active_regions.insert(lbl.trim().to_owned());
                    }
                }
            }
            if let Some(bb) = bbox_from_points(&pts) {
                coverage_bbox.insert("alerts".to_owned(), json!(bb));
            }
            let eff = loaded
                .data
                .issued_utc
                .as_deref()
                .and_then(parse_utc_rfc3339_secs)
                .or(loaded.mtime_epoch_s);
            let age = eff.map(|s| ((server_secs - s) / 60).max(0));
            let fr = classify_freshness(age, STALE_OBS_CADENCE_MIN, STALE_OBS_MIN);
            (
                true,
                loaded.data.issued_utc.or_else(|| loaded.mtime_utc.clone()),
                loaded.mtime_utc,
                age,
                fr,
                fr == "delayed",
            )
        } else {
            meta.record_missing("alerts-live");
            (false, None, None, None, "unavailable", false)
        };

    // Rivers
    let (rivers_ok, rivers_issued, rivers_mtime, rivers_age, rivers_freshness, rivers_stale) =
        if let Some(d) = dir
            && let Some(loaded) = load_waterlevels_live(d)
        {
            meta.record_source(
                "waterlevels-live",
                loaded.data.fetched_utc.as_deref(),
                loaded.mtime_utc.as_deref(),
                loaded.mtime_epoch_s,
                STALE_OBS_CADENCE_MIN,
                STALE_OBS_MIN,
            );
            let mut pts = Vec::new();
            for st in &loaded.data.stations {
                pts.push((st.lat, st.lon));
                if let Some(ref r) = st.region {
                    active_regions.insert(r.clone());
                }
            }
            if let Some(bb) = bbox_from_points(&pts) {
                coverage_bbox.insert("rivers".to_owned(), json!(bb));
            }
            let eff = loaded
                .data
                .fetched_utc
                .as_deref()
                .and_then(parse_utc_rfc3339_secs)
                .or(loaded.mtime_epoch_s);
            let age = eff.map(|s| ((server_secs - s) / 60).max(0));
            let fr = classify_freshness(age, STALE_OBS_CADENCE_MIN, STALE_OBS_MIN);
            (
                true,
                loaded.data.fetched_utc.or_else(|| loaded.mtime_utc.clone()),
                loaded.mtime_utc,
                age,
                fr,
                fr == "delayed",
            )
        } else {
            meta.record_missing("waterlevels-live");
            (false, None, None, None, "unavailable", false)
        };

    // Shelters
    let shelters_cadence = cap_overrides
        .get("relief_centers")
        .and_then(|v| v.get("expected_cadence_min"))
        .and_then(|v| v.as_i64())
        .filter(|&v| v > 0)
        .unwrap_or(STALE_SHELTERS_CADENCE_MIN);
    let shelters_delayed = (shelters_cadence * 2).max(STALE_SHELTERS_MIN);
    let (
        shelters_ok,
        shelters_issued,
        shelters_last_changed,
        shelters_mtime,
        shelters_age,
        shelters_freshness,
        shelters_stale,
    ) = if let Some(d) = dir
        && let Some(loaded) = load_shelters_live(d)
    {
        meta.record_source(
            "shelters-live",
            loaded.data.fetched_utc.as_deref(),
            loaded.mtime_utc.as_deref(),
            loaded.mtime_epoch_s,
            shelters_cadence,
            shelters_delayed,
        );
        meta.enrich_source_extras(
            "shelters-live",
            loaded.data.last_changed_utc.as_deref(),
            None,
            None,
        );
        for sh in &loaded.data.shelters {
            if let Some(ref r) = sh.region {
                active_regions.insert(r.clone());
            }
        }
        let eff = loaded
            .data
            .fetched_utc
            .as_deref()
            .and_then(parse_utc_rfc3339_secs)
            .or(loaded.mtime_epoch_s);
        let age = eff.map(|s| ((server_secs - s) / 60).max(0));
        let fr = classify_freshness(age, shelters_cadence, shelters_delayed);
        (
            true,
            loaded.data.fetched_utc.or_else(|| loaded.mtime_utc.clone()),
            loaded.data.last_changed_utc,
            loaded.mtime_utc,
            age,
            fr,
            fr == "delayed",
        )
    } else {
        meta.record_missing("shelters-live");
        (false, None, None, None, None, "unavailable", false)
    };

    // Synoptic storm systems (weather-global/synoptic.json)
    let (syn_ok, syn_issued, syn_agencies_utc, syn_mtime, syn_age, syn_freshness, syn_stale) =
        if let Some(ref wd) = global_dir
            && let Some(loaded) = load_synoptic_cached(wd)
        {
            let issued = loaded
                .data
                .agencies_updated_utc
                .clone()
                .or_else(|| loaded.data.run_utc.clone())
                .or_else(|| loaded.mtime_utc.clone());
            meta.record_source(
                "synoptic-systems",
                issued.as_deref(),
                loaded.mtime_utc.as_deref(),
                loaded.mtime_epoch_s,
                STALE_SYNOPTIC_CADENCE_MIN,
                STALE_SYNOPTIC_MIN,
            );
            meta.enrich_source_extras(
                "synoptic-systems",
                None,
                loaded.data.run_utc.as_deref(),
                None,
            );
            let eff = issued
                .as_deref()
                .and_then(parse_utc_rfc3339_secs)
                .or(loaded.mtime_epoch_s);
            let age = eff.map(|s| ((server_secs - s) / 60).max(0));
            let fr = classify_freshness(age, STALE_SYNOPTIC_CADENCE_MIN, STALE_SYNOPTIC_MIN);
            (
                true,
                issued,
                loaded.data.agencies_updated_utc.clone(),
                loaded.mtime_utc.clone(),
                age,
                fr,
                fr == "delayed",
            )
        } else {
            (false, None, None, None, None, "unavailable", false)
        };

    // Basin flow graph (basin-flow-graph.v1.json)
    let bfg_loaded = dir.and_then(|d| state.basin_flow_cache.load(d));

    // Live flood basins
    let basins = dir
        .map(|d| load_live_basins_cached(d, &state.basin_grid_cache))
        .unwrap_or_default();
    let basins_ok = !basins.is_empty();

    let make_sub = |id: &str,
                    category: &str,
                    default_status: &str,
                    default_note: &str,
                    issued: Option<String>,
                    last_fetched: Option<String>,
                    age: Option<i64>,
                    freshness: &str,
                    stale: bool|
     -> Value {
        let ov = cap_overrides.get(id);
        let status = ov
            .and_then(|v| v.get("status"))
            .and_then(|v| v.as_str())
            .unwrap_or(default_status);
        let version = ov
            .and_then(|v| v.get("version"))
            .and_then(|v| v.as_str())
            .unwrap_or("live");
        let note = ov
            .and_then(|v| v.get("note"))
            .and_then(|v| v.as_str())
            .unwrap_or(default_note);
        let usable = matches!(status, "verified" | "experimental") && !stale;
        let mut obj = Map::new();
        obj.insert("id".to_owned(), json!(id));
        obj.insert("category".to_owned(), json!(category));
        obj.insert("version".to_owned(), json!(version));
        obj.insert("status".to_owned(), json!(status));
        obj.insert("freshness".to_owned(), json!(freshness));
        obj.insert("usable_for_decisions".to_owned(), json!(usable));
        if let Some(iss) = issued {
            obj.insert("issued_utc".to_owned(), json!(iss));
        }
        if let Some(lf) = last_fetched {
            obj.insert("last_fetched_utc".to_owned(), json!(lf));
        }
        if let Some(a) = age {
            obj.insert("age_min".to_owned(), json!(a));
            obj.insert("stale".to_owned(), json!(stale));
        }
        obj.insert("note".to_owned(), json!(note));
        Value::Object(obj)
    };

    let mut global_qpf_sub = make_sub(
        "global_qpf",
        "precipitation",
        if nwp_ok { "verified" } else { "unavailable" },
        "0.25-deg global NWP rainfall and wind outlook (+0..+72h).",
        nwp_issued.clone(),
        nwp_mtime.clone(),
        nwp_age,
        nwp_freshness,
        nwp_stale,
    );
    if let Value::Object(ref mut m) = global_qpf_sub {
        if let Some(ref ru) = nwp_run_utc {
            m.insert("run_utc".to_owned(), json!(ru));
        }
        if let Some(ref nu) = nwp_next_update {
            m.insert("next_expected_update_utc".to_owned(), json!(nu));
        }
    }

    let mut relief_sub = make_sub(
        "relief_centers",
        "emergency",
        if shelters_ok { "verified" } else { "unavailable" },
        "Open relief-center locations, occupancy, and reported capacity percentages.",
        shelters_issued,
        shelters_mtime,
        shelters_age,
        shelters_freshness,
        shelters_stale,
    );
    if let Value::Object(ref mut m) = relief_sub
        && let Some(ref lc) = shelters_last_changed
    {
        m.insert("last_changed_utc".to_owned(), json!(lc));
    }

    let mut syn_sub = make_sub(
        "synoptic_systems",
        "synoptic",
        if syn_ok { "experimental" } else { "unavailable" },
        "Global 0..+120h tracked cyclones, depressions, lows, official agency names, and IVT/MFC moisture corridors.",
        syn_issued,
        syn_mtime,
        syn_age,
        syn_freshness,
        syn_stale,
    );
    if let Value::Object(ref mut m) = syn_sub
        && let Some(ref au) = syn_agencies_utc
    {
        m.insert("agencies_updated_utc".to_owned(), json!(au));
    }

    let mut bfg_sub = if let Some(ref bfg) = bfg_loaded {
        let g = bfg.data.graph();
        let mut obj = Map::new();
        obj.insert("id".to_owned(), json!("basin_flow_graph"));
        obj.insert("category".to_owned(), json!("hydrology"));
        obj.insert("version".to_owned(), json!(g.schema_version));
        obj.insert("status".to_owned(), json!("active"));
        obj.insert("freshness".to_owned(), json!("fresh"));
        obj.insert("usable_for_decisions".to_owned(), json!(true));
        obj.insert("issued_utc".to_owned(), json!(g.generated_utc));
        obj.insert("dem_source".to_owned(), json!(g.dem_source));
        obj.insert("dem_resolution_m".to_owned(), json!(g.dem_resolution_m));
        obj.insert("graph_revision".to_owned(), json!(g.graph_revision));
        obj.insert("terrain_revision".to_owned(), json!(g.terrain_revision));
        obj.insert("atlas_revision".to_owned(), json!(g.atlas_revision));
        obj.insert("manifest_sha256".to_owned(), json!(g.manifest_sha256));
        obj.insert(
            "coverage_bbox".to_owned(),
            json!([
                round2(g.coverage_bbox.west),
                round2(g.coverage_bbox.south),
                round2(g.coverage_bbox.east),
                round2(g.coverage_bbox.north)
            ]),
        );
        obj.insert("basins".to_owned(), json!(g.basins.len()));
        obj.insert("reaches".to_owned(), json!(g.reaches.len()));
        obj.insert(
            "note".to_owned(),
            json!("DEM-derived downstream river topology, watershed divides, and catchment rain sample graph (topology and observed gauges only)."),
        );
        Value::Object(obj)
    } else {
        make_sub(
            "basin_flow_graph",
            "hydrology",
            "unavailable",
            "Optional DEM-derived basin flow graph (basin-flow-graph.v1.json) not loaded.",
            None,
            None,
            None,
            "unavailable",
            false,
        )
    };
    if let Some(ov) = cap_overrides.get("basin_flow_graph")
        && let Value::Object(ref mut m) = bfg_sub
        && let Some(note) = ov.get("note").and_then(|v| v.as_str())
    {
        m.insert("note".to_owned(), json!(note));
    }

    let manifest_loaded = state
        .context_dir
        .as_deref()
        .and_then(|d| state.terrain_manifest_cache.load(d));
    let manifest_sub = if let Some(ref mf) = manifest_loaded {
        let m = &mf.data.manifest;
        let mut obj = Map::new();
        obj.insert("id".to_owned(), json!("terrain_manifest"));
        obj.insert("category".to_owned(), json!("provenance"));
        obj.insert("version".to_owned(), json!(m.schema_version));
        obj.insert(
            "status".to_owned(),
            json!(if mf.data.integrity_ok {
                "active"
            } else {
                "degraded"
            }),
        );
        obj.insert("release_id".to_owned(), json!(m.release_id));
        obj.insert("integrity_ok".to_owned(), json!(mf.data.integrity_ok));
        obj.insert(
            "degraded_reason".to_owned(),
            json!(mf.data.degraded_reason),
        );
        obj.insert("manifest_sha256".to_owned(), json!(m.manifest_sha256));
        obj.insert("graph_revision".to_owned(), json!(m.graph_revision));
        obj.insert("terrain_revision".to_owned(), json!(m.terrain_revision));
        obj.insert("atlas_revision".to_owned(), json!(m.atlas_revision));
        obj.insert(
            "has_atlas_query_index".to_owned(),
            json!(m.atlas_query_index.is_some() || m.artifacts.contains_key("atlas_query_index")),
        );
        obj.insert(
            "has_reach_solver_crosswalk".to_owned(),
            json!(
                m.reach_solver_crosswalk.is_some()
                    || m.artifacts.contains_key("reach_solver_crosswalk")
            ),
        );
        obj.insert(
            "has_solver_spec".to_owned(),
            json!(m.solver_spec.is_some() || m.artifacts.contains_key("solver_spec")),
        );
        obj.insert(
            "artifact_count".to_owned(),
            json!(m.artifacts.len()),
        );
        Value::Object(obj)
    } else {
        make_sub(
            "terrain_manifest",
            "provenance",
            "unavailable",
            "Optional content-digest manifest (atlas-terrain-manifest.json) not loaded.",
            None,
            None,
            None,
            "unavailable",
            false,
        )
    };

    let subsystems = vec![
        manifest_sub,
        make_sub(
            "radar_nowcast",
            "precipitation",
            if radar_ok { "verified" } else { "unavailable" },
            "0..+3h radar advection nowcast; +4..+6h blends toward global NWP.",
            radar_issued,
            radar_mtime,
            radar_age,
            radar_freshness,
            radar_stale,
        ),
        global_qpf_sub,
        make_sub(
            "thermodynamics",
            "convection",
            if thermo_ok { "experimental" } else { "unavailable" },
            "0.25-deg MUCAPE, TCWV, and CIN convective potential (+0..+72h).",
            nwp_issued,
            nwp_mtime,
            nwp_age,
            if thermo_ok { nwp_freshness } else { "unavailable" },
            nwp_stale,
        ),
        make_sub(
            "flash_flood_alerts",
            "alerts",
            if alerts_ok { "verified" } else { "unavailable" },
            "Multi-horizon flash-flood alerts (0..+3h Warnings, +4..+24h Watches).",
            alerts_issued,
            alerts_mtime,
            alerts_age,
            alerts_freshness,
            alerts_stale,
        ),
        make_sub(
            "river_levels_obs",
            "hydrology",
            if rivers_ok { "verified" } else { "unavailable" },
            "Observed river-level telemetry against station thresholds.",
            rivers_issued,
            rivers_mtime,
            rivers_age,
            rivers_freshness,
            rivers_stale,
        ),
        make_sub(
            "river_stage_forecast",
            "hydrology",
            "gated_unverified",
            "Gated until verification criteria pass; not exposed as an active forecast tool.",
            None,
            None,
            None,
            "unavailable",
            false,
        ),
        relief_sub,
        syn_sub,
        bfg_sub,
        make_sub(
            "live_flood_basins",
            "hydraulics",
            if basins_ok { "experimental" } else { "unavailable" },
            "Active 2D shallow-water flood-depth envelopes for configured basins.",
            basins.first().and_then(|b| b.mtime_utc.clone()),
            basins.first().and_then(|b| b.mtime_utc.clone()),
            None,
            if basins_ok { "fresh" } else { "unavailable" },
            false,
        ),
    ];

    let recent_verification = dir
        .and_then(|d| resolve_data_file(d, "verification-daily.jsonl"))
        .and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|txt| {
            txt.lines()
                .rev()
                .find(|l| !l.trim().is_empty())
                .and_then(|l| serde_json::from_str::<Value>(l).ok())
        });

    let presets: Vec<Value> = state
        .config
        .presets
        .iter()
        .map(|p| {
            json!({
                "id": p.id,
                "name": p.name,
                "lat": p.lat,
                "lon": p.lon,
                "zoom": p.zoom,
            })
        })
        .collect();

    meta.add_caveat(CAVEAT_HORIZON);
    if !is_river_stage_forecast_verified(dir) {
        meta.add_caveat(CAVEAT_GATED_CREST);
    }

    let regions_vec: Vec<String> = active_regions.into_iter().collect();
    let product_capabilities = dir.and_then(|d| {
        let live_dir = d.join("live");
        let entries = std::fs::read_dir(live_dir).ok()?;
        let mut caps = Vec::new();
        for ent in entries.flatten() {
            let gp = ent.path().join("grid.json");
            if !gp.is_file() {
                continue;
            }
            let Ok(txt) = std::fs::read_to_string(&gp) else {
                continue;
            };
            let Ok(val) = serde_json::from_str::<Value>(&txt) else {
                continue;
            };
            if let Some(pc) = val.get("product_capabilities") {
                let basin_id = ent.file_name().to_string_lossy().into_owned();
                caps.push(json!({
                    "basin_id": basin_id,
                    "product": pc.get("product"),
                    "source_dem_resolution_m": pc.get("source_dem_resolution_m"),
                    "analytical_grid_resolution_m": pc.get("analytical_grid_resolution_m"),
                    "hydraulic_simulation": pc.get("hydraulic_simulation"),
                }));
            }
        }
        caps.sort_by(|a, b| {
            a["basin_id"]
                .as_str()
                .unwrap_or("")
                .cmp(b["basin_id"].as_str().unwrap_or(""))
        });
        (!caps.is_empty()).then_some(Value::Array(caps))
    });
    Ok(json!({
        "about": build_about_payload(state),
        "subsystems": subsystems,
        "coverage_bbox": Value::Object(coverage_bbox),
        "active_regions": regions_vec,
        "presets": presets,
        "product_capabilities": product_capabilities,
        "recent_verification": recent_verification,
        "meta": meta.build(),
    }))
}

fn build_about_payload(state: &ApiState) -> Value {
    let homepage = state
        .config
        .public_base_url
        .as_deref()
        .map(|s| s.trim().trim_end_matches('/'))
        .filter(|s| !s.is_empty())
        .unwrap_or("https://arus.mata.ngo");
    let deployment_note = state
        .context_dir
        .as_deref()
        .and_then(|d| load_json_file::<Value>(d, "capabilities.json"))
        .and_then(|c| {
            c.data
                .get("deployment_note")
                .and_then(value_as_nonempty_str)
        })
        .or_else(|| state.config.meta_description.clone())
        .unwrap_or_else(|| {
            "Live public proof deployment of ARUS powered by regional hydrological and meteorological feeds."
                .to_owned()
        });
    json!({
        "brand": "ARUS",
        "title": "ARUS — Hydrological Intelligence Platform",
        "motto": "From rainfall to flood. From prediction to prevention.",
        "developer": {
            "name": "Malaysia AI Technical Alliance (MATA)",
            "url": "https://mata.ngo",
        },
        "repository": "https://github.com/farhan-syah/arus",
        "homepage": homepage,
        "logo_url": format!("{homepage}/assets/og-card.png"),
        "license": "MIT OR Apache-2.0",
        "engine": "hydr 2D shallow-water hydraulic solver + multi-horizon radar/NWP hydrological pipeline",
        "self_hosting": "ARUS is a globally portable, open-source platform built for BYOD (Bring Your Own Data). Organizations anywhere can self-host ARUS by connecting their own terrain (DEM), radar/NWP weather, river-gauge, and relief-center feeds.",
        "deployment_note": deployment_note,
    })
}

#[derive(Debug, Clone)]
struct SiteTarget {
    label: Option<String>,
    lat: f64,
    lon: f64,
}

fn tool_get_site_verdict(state: &ApiState, args: Value) -> Result<Value, String> {
    let hazard_radius_km = args
        .get("hazard_radius_km")
        .and_then(|v| v.as_f64())
        .unwrap_or(10.0);
    let shelter_radius_km = args
        .get("shelter_radius_km")
        .and_then(|v| v.as_f64())
        .unwrap_or(25.0);
    if !(5.0..=50.0).contains(&hazard_radius_km) {
        return Err("hazard_radius_km must be in [5, 50]".to_owned());
    }
    if !(5.0..=100.0).contains(&shelter_radius_km) {
        return Err("shelter_radius_km must be in [5, 100]".to_owned());
    }

    let has_single = args.get("lat").is_some() || args.get("lon").is_some();
    let has_multi = args.get("locations").is_some();
    if has_single && has_multi {
        return Err("provide either (lat, lon) or locations[], not both".to_owned());
    }
    if !has_single && !has_multi {
        return Err("provide (lat, lon) or locations[]".to_owned());
    }

    let targets: Vec<SiteTarget> = if has_multi {
        let arr = args
            .get("locations")
            .and_then(|v| v.as_array())
            .ok_or_else(|| "locations must be an array of 1..5 objects".to_owned())?;
        if arr.is_empty() || arr.len() > 5 {
            return Err("locations must contain 1..=5 items".to_owned());
        }
        let mut out = Vec::with_capacity(arr.len());
        for item in arr {
            let lat = item
                .get("lat")
                .and_then(|v| v.as_f64())
                .ok_or_else(|| "each location requires numeric lat".to_owned())?;
            let lon = item
                .get("lon")
                .and_then(|v| v.as_f64())
                .ok_or_else(|| "each location requires numeric lon".to_owned())?;
            validate_lat_lon(lat, lon)?;
            let label = item.get("label").and_then(value_as_nonempty_str);
            out.push(SiteTarget { label, lat, lon });
        }
        out
    } else {
        let lat = args
            .get("lat")
            .and_then(|v| v.as_f64())
            .ok_or_else(|| "missing numeric lat".to_owned())?;
        let lon = args
            .get("lon")
            .and_then(|v| v.as_f64())
            .ok_or_else(|| "missing numeric lon".to_owned())?;
        validate_lat_lon(lat, lon)?;
        vec![SiteTarget {
            label: None,
            lat,
            lon,
        }]
    };

    let server_secs = now_epoch_secs();
    let mut meta = MetaBuilder::new(server_secs);
    let dir = state.context_dir.as_deref();

    let alerts_file = dir.and_then(|d| load_json_file::<AlertsLiveFile>(d, "alerts-live.json"));
    if let Some(ref af) = alerts_file {
        meta.record_source(
            "alerts-live",
            af.data.issued_utc.as_deref(),
            af.mtime_utc.as_deref(),
            af.mtime_epoch_s,
            STALE_OBS_CADENCE_MIN,
            STALE_OBS_MIN,
        );
    } else {
        meta.record_missing("alerts-live");
    }

    let rain_obs = dir.and_then(load_rain_obs_live);
    if let Some(ref ro) = rain_obs {
        meta.record_source(
            "rain-obs-live",
            ro.data.fetched_utc.as_deref(),
            ro.mtime_utc.as_deref(),
            ro.mtime_epoch_s,
            STALE_OBS_CADENCE_MIN,
            STALE_OBS_MIN,
        );
    } else {
        meta.record_missing("rain-obs-live");
    }

    let rivers_file = dir.and_then(load_waterlevels_live);
    if let Some(ref rf) = rivers_file {
        meta.record_source(
            "waterlevels-live",
            rf.data.fetched_utc.as_deref(),
            rf.mtime_utc.as_deref(),
            rf.mtime_epoch_s,
            STALE_OBS_CADENCE_MIN,
            STALE_OBS_MIN,
        );
    } else {
        meta.record_missing("waterlevels-live");
    }

    let shelters_file = dir.and_then(load_shelters_live);
    if let Some(ref sf) = shelters_file {
        meta.record_source(
            "shelters-live",
            sf.data.fetched_utc.as_deref(),
            sf.mtime_utc.as_deref(),
            sf.mtime_epoch_s,
            STALE_SHELTERS_CADENCE_MIN,
            STALE_SHELTERS_MIN,
        );
        meta.enrich_source_extras(
            "shelters-live",
            sf.data.last_changed_utc.as_deref(),
            None,
            None,
        );
    } else {
        meta.record_missing("shelters-live");
    }

    let basins = dir
        .map(|d| load_live_basins_cached(d, &state.basin_grid_cache))
        .unwrap_or_default();

    let rdir = resolve_weather_regional_dir(state);
    let wdir = resolve_weather_global_dir(state);

    let mut sites_out = Vec::with_capacity(targets.len());
    let mut ranked: Vec<(u8, f64, String)> = Vec::with_capacity(targets.len());

    for (idx, target) in targets.iter().enumerate() {
        let (verdict_obj, peak_rank, peak_rain) = compute_single_site_verdict(
            state,
            dir,
            target,
            hazard_radius_km,
            shelter_radius_km,
            server_secs,
            alerts_file.as_ref(),
            rain_obs.as_ref(),
            rivers_file.as_ref(),
            shelters_file.as_ref(),
            &basins,
            rdir.as_deref(),
            wdir.as_deref(),
            &mut meta,
        );
        let name_key = target
            .label
            .clone()
            .unwrap_or_else(|| format!("site_{}", idx + 1));
        ranked.push((peak_rank, peak_rain, name_key));
        sites_out.push(verdict_obj);
    }

    meta.add_caveat(CAVEAT_HORIZON);
    meta.add_caveat(CAVEAT_NO_ROAD_CLOSURES);
    if !is_river_stage_forecast_verified(dir) {
        meta.add_caveat(CAVEAT_GATED_CREST);
    }

    if !has_multi {
        let mut obj = match sites_out.into_iter().next() {
            Some(Value::Object(m)) => m,
            _ => Map::new(),
        };
        obj.insert("meta".to_owned(), meta.build());
        Ok(Value::Object(obj))
    } else {
        ranked.sort_by(|a, b| {
            b.0.cmp(&a.0)
                .then_with(|| b.1.total_cmp(&a.1))
                .then_with(|| a.2.cmp(&b.2))
        });
        let ranked_names: Vec<String> = ranked.into_iter().map(|(_, _, n)| n).collect();
        Ok(json!({
            "sites": sites_out,
            "ranked_by_peak_risk": ranked_names,
            "meta": meta.build(),
        }))
    }
}

#[allow(clippy::too_many_arguments)]
fn compute_single_site_verdict(
    state: &ApiState,
    dir: Option<&Path>,
    target: &SiteTarget,
    hazard_radius_km: f64,
    shelter_radius_km: f64,
    server_secs: i64,
    alerts_file: Option<&LoadedFile<AlertsLiveFile>>,
    rain_obs: Option<&LoadedFile<RainObsLoaded>>,
    rivers_file: Option<&LoadedFile<WaterlevelsLoaded>>,
    shelters_file: Option<&LoadedFile<SheltersLoaded>>,
    basins: &[Arc<CachedBasinGrid>],
    rdir: Option<&Path>,
    wdir: Option<&Path>,
    meta: &mut MetaBuilder,
) -> (Value, u8, f64) {
    let (lat, lon) = (target.lat, target.lon);
    let (elev_m, grad) = dir
        .map(|d| sample_elevation_and_grad(d, lat, lon))
        .unwrap_or((None, None));

    let radar_res = rdir.and_then(|rd| sample_radar_domain(rd, &state.weather_cache, lat, lon, server_secs));
    let mut in_radar_domain = false;
    let mut radar_stale = true;
    if let Some(ref rr) = radar_res {
        in_radar_domain = rr.in_domain;
        meta.record_source(
            "radar-2km",
            rr.issued_utc.as_deref(),
            rr.mtime_utc.as_deref(),
            rr.mtime_epoch_s,
            STALE_OBS_CADENCE_MIN,
            STALE_OBS_MIN,
        );
        let eff = rr
            .issued_utc
            .as_deref()
            .and_then(parse_utc_rfc3339_secs)
            .or(rr.mtime_epoch_s);
        radar_stale = eff.is_none_or(|s| (server_secs - s) / 60 > STALE_OBS_MIN);
    } else {
        meta.record_missing("radar-2km");
    }

    let nwp_res = wdir.and_then(|wd| {
        sample_global_nwp(wd, &state.weather_cache, lat, lon, 48, grad, server_secs)
    });
    if let Some(ref nr) = nwp_res {
        meta.record_source(
            "weather-global",
            Some(nr.freshness_utc.as_str()),
            nr.mtime_utc.as_deref(),
            nr.mtime_epoch_s,
            STALE_NWP_CADENCE_MIN,
            STALE_NWP_MIN,
        );
        meta.enrich_source_extras(
            "weather-global",
            None,
            Some(nr.run_utc.as_str()),
            nr.next_expected_update_utc.as_deref(),
        );
    } else {
        meta.record_missing("weather-global");
    }

    // Active alerts matching (lat, lon)
    let mut matched_alerts: Vec<NormalizedAlert> = Vec::new();
    let mut in_alert_domain = false;
    if let Some(af) = alerts_file {
        let mut all_pts = Vec::new();
        for frame in &af.data.frames {
            let lead_min = frame
                .valid_ms
                .map(|ms| (ms / 1000 - server_secs) / 60)
                .or(frame.lead_min)
                .unwrap_or(0);
            let valid_utc = frame.valid_ms.and_then(|ms| format_utc_rfc3339(ms / 1000));
            for a in &frame.alerts {
                all_pts.push((a.lat, a.lon));
                if !(-60..=24 * 60).contains(&lead_min) {
                    continue;
                }
                let d = haversine_km(lat, lon, a.lat, a.lon);
                if d <= a.radius_km.max(5.0) {
                    matched_alerts.push(NormalizedAlert {
                        event_id: a.event_id.clone(),
                        lat: a.lat,
                        lon: a.lon,
                        radius_km: a.radius_km,
                        tier: a.tier.to_ascii_lowercase(),
                        ibf_tier: a.ibf_tier.as_deref().map(str::to_ascii_lowercase),
                        severity: a.severity.as_deref().map(str::to_ascii_lowercase),
                        ibi_score: a.ibi_score.map(round2),
                        runoff_q_mm: a.runoff_q_mm.map(round2),
                        api_72h_mm: a.api_72h_mm.map(round2),
                        hydro_escalated: a.hydro_escalated,
                        hydro_status: a.hydro_status.as_deref().map(str::to_ascii_lowercase),
                        trigger: a.trigger.clone(),
                        source: frame.source.clone(),
                        label: a.label.clone(),
                        state: extract_alert_state(a.state.as_deref(), a.label.as_deref()),
                        nearest_reference: None,
                        code: a.code.clone(),
                        valid_utc: valid_utc.clone(),
                        lead_min,
                        peak_mm_hr: a.peak_mm_hr.map(round2),
                        peak_3h_mm: a.peak_3h_mm.map(round2),
                        peak_6h_mm: a.peak_6h_mm.map(round2),
                        peak_12h_mm: a.peak_12h_mm.map(round2),
                        peak_24h_mm: a.peak_24h_mm.map(round2),
                    });
                }
            }
        }
        if let Some([min_lon, min_lat, max_lon, max_lat]) = bbox_from_points(&all_pts) {
            in_alert_domain = lon >= min_lon - 1.0
                && lon <= max_lon + 1.0
                && lat >= min_lat - 1.0
                && lat <= max_lat + 1.0;
        }
    }
    if in_radar_domain {
        in_alert_domain = true;
    }

    // Nearest rain obs within 15 km
    let nearest_obs = rain_obs.and_then(|ro| {
        ro.data
            .points
            .iter()
            .map(|p| (haversine_km(lat, lon, p.lat, p.lon), p))
            .filter(|(d, _)| *d <= 15.0)
            .min_by(|a, b| a.0.total_cmp(&b.0))
            .map(|(_, p)| p)
    });

    // Build combined timeline steps
    let radar_steps = radar_res.as_ref().map(|r| r.steps.as_slice()).unwrap_or(&[]);
    let nwp_steps = nwp_res.as_ref().map(|n| n.steps.as_slice()).unwrap_or(&[]);

    // Current rain + wind
    let (now_mm_hr, now_source) = if let Some(obs) = nearest_obs
        && let Some(r1) = obs.rain_1h_mm
    {
        (r1, "obs")
    } else if let Some(rs) = radar_steps
        .iter()
        .min_by(|a, b| a.lead_h.abs().total_cmp(&b.lead_h.abs()))
        && rs.lead_h.abs() <= 1.0
    {
        (rs.rain_mm_hr, "radar")
    } else if let Some(ns) = nwp_steps
        .iter()
        .min_by(|a, b| a.lead_h.abs().total_cmp(&b.lead_h.abs()))
    {
        (ns.rain_mm_hr, "nwp")
    } else {
        (0.0, "unavailable")
    };

    let wind_speed_ms = nwp_steps
        .iter()
        .min_by(|a, b| a.lead_h.abs().total_cmp(&b.lead_h.abs()))
        .and_then(|s| s.wind_speed_ms)
        .map(round1);
    let peak_wind_next_3h_ms = nwp_steps
        .iter()
        .filter(|s| s.lead_h >= -1.0 && s.lead_h <= 3.5)
        .filter_map(|s| s.wind_speed_ms)
        .fold(None, |acc: Option<f64>, v| Some(acc.map_or(v, |a| a.max(v))))
        .map(round1);

    // Hourly series (0..+24h) preferring radar for 0..+6h and NWP beyond
    let mut hourly_series = Vec::new();
    let mut total_3h = 0.0_f64;
    let mut total_6h = 0.0_f64;
    let mut total_12h = 0.0_f64;
    let mut total_24h = 0.0_f64;
    let mut total_48h = 0.0_f64;
    let mut peak_1h_3h = 0.0_f64;

    for h in 0..48u32 {
        let target_h = f64::from(h);
        let (rate, src) = if h <= 6
            && let Some(rs) = radar_steps
                .iter()
                .find(|s| (s.lead_h - target_h).abs() < 0.51)
        {
            (rs.rain_mm_hr, rs.source)
        } else if let Some(ns) = nwp_steps
            .iter()
            .min_by(|a, b| (a.lead_h - target_h).abs().total_cmp(&(b.lead_h - target_h).abs()))
            && (ns.lead_h - target_h).abs() <= 3.0
        {
            (ns.rain_mm_hr, "global-nwp")
        } else {
            continue;
        };
        if h < 3 {
            total_3h += rate;
            peak_1h_3h = peak_1h_3h.max(rate);
        }
        if h < 6 {
            total_6h += rate;
        }
        if h < 12 {
            total_12h += rate;
        }
        if h < 24 {
            total_24h += rate;
            if let Some(v_utc) = format_utc_rfc3339(server_secs + i64::from(h) * 3600) {
                hourly_series.push(json!({
                    "valid_utc": v_utc,
                    "mm_hr": round2(rate),
                    "source": src,
                }));
            }
        }
        total_48h += rate;
    }

    // Calibrated outlook windows: 0_3h, 3_12h, 12_24h, 24_48h
    let window_specs: [(&str, u32, u32, f64, &str); 4] = [
        (
            "0_3h",
            0,
            3,
            35.0,
            if in_radar_domain && !radar_stale {
                "high"
            } else {
                "medium"
            },
        ),
        ("3_12h", 3, 12, 65.0, "medium"),
        ("12_24h", 12, 24, 80.0, "low"),
        ("24_48h", 24, 48, 110.0, "low"),
    ];

    let mut outlook_windows = Vec::with_capacity(4);
    let mut window_levels: [&str; 4] = ["none"; 4];

    for (wi, &(wname, start_h, end_h, rain_watch_mm, conf)) in window_specs.iter().enumerate() {
        let mut w_rain = 0.0_f64;
        let mut w_peak = 0.0_f64;
        for h in start_h..end_h {
            let th = f64::from(h);
            let rate = if h <= 6
                && let Some(rs) = radar_steps.iter().find(|s| (s.lead_h - th).abs() < 0.51)
            {
                rs.rain_mm_hr
            } else if let Some(ns) = nwp_steps
                .iter()
                .min_by(|a, b| (a.lead_h - th).abs().total_cmp(&(b.lead_h - th).abs()))
                && (ns.lead_h - th).abs() <= 3.0
            {
                ns.rain_mm_hr
            } else {
                0.0
            };
            w_rain += rate;
            w_peak = w_peak.max(rate);
        }

        let mut p90_peak: Option<f64> = None;
        let mut w_oro_max: Option<f64> = None;
        let mut conv_best: Option<&'static str> = None;
        for ns in nwp_steps {
            if ns.lead_h >= f64::from(start_h) - 1.5 && ns.lead_h <= f64::from(end_h) + 1.5 {
                if let Some(p90) = ns.p90_mm_hr {
                    p90_peak = Some(p90_peak.map_or(p90, |a| a.max(p90)));
                }
                if let Some(wo) = ns.w_oro_proxy {
                    w_oro_max = Some(w_oro_max.map_or(wo, |a| a.max(wo)));
                }
                if let Some(cp) = ns.convective_potential {
                    let rank = |s: &str| match s {
                        "high" => 2,
                        "moderate" => 1,
                        _ => 0,
                    };
                    if conv_best.is_none_or(|cur| rank(cp) > rank(cur)) {
                        conv_best = Some(cp);
                    }
                }
            }
        }

        let start_min = if wi == 0 {
            -60
        } else {
            i64::from(start_h) * 60
        };
        let end_min = i64::from(end_h) * 60;
        let mut alert_count = 0usize;
        let mut has_warn_alert = false;
        let mut has_watch_alert = false;
        let mut max_alert_peak = 0.0_f64;
        for a in &matched_alerts {
            if a.lead_min >= start_min && a.lead_min < end_min {
                alert_count += 1;
                if a.tier == "warning" {
                    has_warn_alert = true;
                    max_alert_peak = max_alert_peak.max(a.peak_mm_hr.unwrap_or(0.0));
                } else {
                    has_watch_alert = true;
                }
            }
        }

        let p90_local = p90_peak.map(p90_local_peak);
        let conv_watch = conv_best == Some("high")
            && (p90_peak.is_some_and(|p| p >= 3.0)
                || w_oro_max.is_some_and(|w| w > 0.05)
                || w_rain >= 15.0);

        let mut w_level = "none";
        if wi == 0 {
            // 0..+3h can reach warning/danger from radar alerts
            if has_warn_alert && max_alert_peak >= 50.0 {
                w_level = "danger";
            } else if has_warn_alert {
                w_level = "warning";
            } else if has_watch_alert || w_rain >= rain_watch_mm || conv_watch {
                w_level = "watch";
            }
        } else {
            // +4..+48h NWP windows are strictly capped at watch
            let p90_watch = p90_peak.is_some_and(|p| p >= 6.0);
            if has_watch_alert || has_warn_alert || w_rain >= rain_watch_mm || p90_watch || conv_watch
            {
                w_level = "watch";
            }
        }
        window_levels[wi] = w_level;

        let mut w_obj = Map::new();
        w_obj.insert("window".to_owned(), json!(wname));
        w_obj.insert(
            "start_utc".to_owned(),
            json!(format_utc_rfc3339(server_secs + i64::from(start_h) * 3600).unwrap_or_default()),
        );
        w_obj.insert(
            "end_utc".to_owned(),
            json!(format_utc_rfc3339(server_secs + i64::from(end_h) * 3600).unwrap_or_default()),
        );
        w_obj.insert("risk_level".to_owned(), json!(w_level));
        w_obj.insert("confidence".to_owned(), json!(conf));
        w_obj.insert("total_rain_mm".to_owned(), json!(round2(w_rain)));
        w_obj.insert("peak_mm_hr".to_owned(), json!(round2(w_peak)));
        w_obj.insert("intensity_band".to_owned(), json!(intensity_band(w_peak)));
        if let Some(p90) = p90_peak {
            w_obj.insert("p90_peak_mm_hr".to_owned(), json!(round2(p90)));
        }
        if let Some(p90l) = p90_local {
            w_obj.insert("p90_local_peak_mm_hr".to_owned(), json!(round1(p90l)));
        }
        if let Some(cp) = conv_best {
            w_obj.insert("convective_potential".to_owned(), json!(cp));
        }
        w_obj.insert("alert_count".to_owned(), json!(alert_count));
        outlook_windows.push(Value::Object(w_obj));
    }

    // Nearby rivers (hazard_radius_km for escalation, max(hazard_radius_km, 20) for antecedent)
    let antecedent_radius_km = hazard_radius_km.max(20.0);
    let mut nearby_rivers_all: Vec<(f64, &NormalizedRiverStation)> = rivers_file
        .map(|rf| {
            rf.data
                .stations
                .iter()
                .filter(|st| st.kind != "tide")
                .map(|st| (haversine_km(lat, lon, st.lat, st.lon), st))
                .filter(|(d, _)| *d <= antecedent_radius_km)
                .collect()
        })
        .unwrap_or_default();
    nearby_rivers_all.sort_by(|a, b| a.0.total_cmp(&b.0));

    let max_river_hazard_rank = nearby_rivers_all
        .iter()
        .filter(|(d, _)| *d <= hazard_radius_km)
        .map(|(_, st)| river_status_rank(&st.status))
        .max()
        .unwrap_or(0);
    let antecedent_river_elevated = nearby_rivers_all
        .iter()
        .any(|(_, st)| river_status_rank(&st.status) >= 1);

    let nearby_rivers: Vec<Value> = nearby_rivers_all
        .iter()
        .filter(|(d, _)| *d <= hazard_radius_km)
        .take(3)
        .map(|(d, st)| {
            json!({
                "station_id": st.station_id,
                "name": st.name,
                "region": st.region,
                "lat": st.lat,
                "lon": st.lon,
                "status": st.status,
                "level_m": round2(st.level_m),
                "alert_m": st.alert_m,
                "warning_m": st.warning_m,
                "danger_m": st.danger_m,
                "trend": st.trend,
                "delta_1h_m": st.delta_1h_m,
                "delta_3h_m": st.delta_3h_m,
                "updated_utc": st.updated_utc,
                "distance_km": round1(*d),
            })
        })
        .collect();

    // Nearby shelters
    let mut nearby_shelters_all: Vec<(f64, &NormalizedShelter)> = shelters_file
        .map(|sf| {
            sf.data
                .shelters
                .iter()
                .map(|sh| (haversine_km(lat, lon, sh.lat, sh.lon), sh))
                .filter(|(d, _)| *d <= shelter_radius_km)
                .collect()
        })
        .unwrap_or_default();
    nearby_shelters_all.sort_by(|a, b| a.0.total_cmp(&b.0));
    let nearby_shelters: Vec<Value> = nearby_shelters_all
        .into_iter()
        .take(3)
        .map(|(d, sh)| {
            json!({
                "name": sh.name,
                "region": sh.region,
                "district": sh.district,
                "lat": sh.lat,
                "lon": sh.lon,
                "occupants": sh.occupants,
                "capacity_pct": sh.capacity_pct,
                "distance_km": round1(d),
            })
        })
        .collect();

    // Flood depth from live basins
    let basin_hit = sample_basin_depth(basins, lat, lon);
    let in_flood_basin = basin_hit.is_some();
    let (flood_depth_val, depth_m_opt) = if let Some((bid, depth)) = basin_hit {
        (
            json!({
                "status": "modeled",
                "basin_id": bid,
                "depth_m": round2(depth),
                "hazard": flood_hazard_band(depth),
            }),
            Some(depth),
        )
    } else if basins.is_empty() {
        (json!({ "status": "data_unavailable" }), None)
    } else {
        (json!({ "status": "no_active_basin_coverage" }), None)
    };

    // Derive now_level, next_24h_level, next_48h_level, drivers, antecedent_note
    let mut now_level = window_levels[0];
    let mut drivers: Vec<String> = Vec::new();
    if let Some(d) = depth_m_opt {
        if d >= 0.5 {
            now_level = max_risk(now_level, "danger");
            drivers.push(format!("modeled flood depth {:.2} m", d));
        } else if d >= 0.15 {
            now_level = max_risk(now_level, "warning");
            drivers.push(format!("modeled flood depth {:.2} m", d));
        }
    }
    if max_river_hazard_rank >= 3 {
        now_level = max_risk(now_level, "danger");
        drivers.push(format!("nearby river at danger within {hazard_radius_km:.0} km"));
    } else if max_river_hazard_rank == 2 {
        now_level = max_risk(now_level, "warning");
        drivers.push(format!("nearby river at warning within {hazard_radius_km:.0} km"));
    } else if max_river_hazard_rank == 1 {
        now_level = max_risk(now_level, "watch");
        drivers.push(format!("nearby river at alert within {hazard_radius_km:.0} km"));
    }
    if !matched_alerts.is_empty() {
        drivers.push(format!("{} active alert(s) covering point", matched_alerts.len()));
    }
    if window_levels[1] == "watch" || window_levels[2] == "watch" {
        drivers.push("elevated +3..+24h rainfall or p90 watch signal".to_owned());
    }
    if window_levels[3] == "watch" {
        drivers.push("elevated +24..+48h rainfall or p90 watch signal".to_owned());
    }

    let obs_24h_mm = nearest_obs.and_then(|o| o.rain_24h_mm).unwrap_or(0.0);
    let alert_24h_mm = matched_alerts
        .iter()
        .filter_map(|a| a.peak_24h_mm)
        .fold(0.0_f64, f64::max);
    let high_antecedent_rain = obs_24h_mm >= 80.0 || alert_24h_mm >= 80.0;
    let antecedent_note = if antecedent_river_elevated && high_antecedent_rain {
        Some(format!(
            "Rivers within {antecedent_radius_km:.0} km are already elevated and 24h rain exceeds 80 mm; saturated ground lowers the rain needed for flooding."
        ))
    } else if antecedent_river_elevated {
        Some(format!(
            "Rivers within {antecedent_radius_km:.0} km are already at alert or higher; additional rain can trigger rapid flooding."
        ))
    } else if high_antecedent_rain {
        Some("Recent 24h rainfall exceeds 80 mm; saturated soil increases runoff risk from additional rain.".to_owned())
    } else {
        None
    };

    if antecedent_river_elevated || total_24h >= 80.0 {
        meta.add_caveat(CAVEAT_DOWNSTREAM_LAG);
    }

    let next_24h_level = max_risk(now_level, max_risk(window_levels[1], window_levels[2]));
    let next_48h_level = max_risk(next_24h_level, window_levels[3]);

    let physical_context = summarize_physical_context(nwp_steps);
    let synoptic_loaded = wdir.and_then(load_synoptic_cached);
    let (synoptic_context, synoptic_driver) = if let Some(ref syn) = synoptic_loaded {
        meta.record_source(
            "synoptic-systems",
            syn.data.run_utc.as_deref(),
            syn.mtime_utc.as_deref(),
            syn.mtime_epoch_s,
            STALE_SYNOPTIC_CADENCE_MIN,
            STALE_SYNOPTIC_MIN,
        );
        summarize_synoptic_context(syn, lat, lon, server_secs)
    } else {
        (Value::Null, None)
    };
    if let Some(sd) = synoptic_driver {
        drivers.push(sd);
    }

    let mut loc_obj = Map::new();
    if let Some(ref lbl) = target.label {
        loc_obj.insert("label".to_owned(), json!(lbl));
    }
    loc_obj.insert("lat".to_owned(), json!(lat));
    loc_obj.insert("lon".to_owned(), json!(lon));
    loc_obj.insert("elevation_m".to_owned(), json!(elev_m.map(round1)));

    let mut rs_obj = Map::new();
    rs_obj.insert("now_level".to_owned(), json!(now_level));
    rs_obj.insert("next_24h_level".to_owned(), json!(next_24h_level));
    rs_obj.insert("next_48h_level".to_owned(), json!(next_48h_level));
    rs_obj.insert("drivers".to_owned(), json!(drivers));
    if let Some(note) = antecedent_note {
        rs_obj.insert("antecedent_note".to_owned(), json!(note));
    }

    let verdict = json!({
        "location": Value::Object(loc_obj),
        "coverage": {
            "in_radar_domain": in_radar_domain,
            "in_alert_domain": in_alert_domain,
            "in_flood_basin": in_flood_basin,
        },
        "risk_summary": Value::Object(rs_obj),
        "physical_context": physical_context,
        "synoptic_context": synoptic_context,
        "outlook_windows": outlook_windows,
        "rainfall": {
            "now_mm_hr": round2(now_mm_hr),
            "now_intensity_band": intensity_band(now_mm_hr),
            "now_source": now_source,
            "wind_speed_ms": wind_speed_ms,
            "peak_wind_next_3h_ms": peak_wind_next_3h_ms,
            "peak_1h_next_3h_mm_hr": round2(peak_1h_3h),
            "total_3h_mm": round2(total_3h),
            "total_6h_mm": round2(total_6h),
            "total_12h_mm": round2(total_12h),
            "total_24h_mm": round2(total_24h),
            "total_48h_mm": round2(total_48h),
            "hourly_series": hourly_series,
        },
        "active_alerts": matched_alerts,
        "nearby_rivers": nearby_rivers,
        "nearby_shelters": nearby_shelters,
        "flood_depth": flood_depth_val,
    });

    (verdict, risk_rank(next_48h_level), total_24h)
}

fn tool_list_active_alerts(state: &ApiState, args: Value) -> Result<Value, String> {
    let region_lc = args
        .get("region")
        .and_then(value_as_nonempty_str)
        .map(|s| s.to_ascii_lowercase());
    let horizon_hours = args
        .get("horizon_hours")
        .and_then(|v| v.as_f64())
        .unwrap_or(6.0);
    if !(0.0..=24.0).contains(&horizon_hours) {
        return Err("horizon_hours must be in [0, 24]".to_owned());
    }
    let tier_filter = args
        .get("tier")
        .and_then(|v| v.as_str())
        .unwrap_or("all")
        .to_ascii_lowercase();
    if !matches!(tier_filter.as_str(), "all" | "warning" | "watch") {
        return Err("tier must be 'all', 'warning', or 'watch'".to_owned());
    }
    let ibf_tier_filter = args
        .get("ibf_tier")
        .and_then(|v| v.as_str())
        .unwrap_or("all")
        .to_ascii_lowercase();
    if !matches!(ibf_tier_filter.as_str(), "all" | "red" | "amber" | "yellow") {
        return Err("ibf_tier must be 'all', 'red', 'amber', or 'yellow'".to_owned());
    }
    let limit = args
        .get("limit")
        .and_then(|v| v.as_u64())
        .and_then(|v| usize::try_from(v).ok())
        .unwrap_or(20)
        .clamp(1, 50);

    let spatial_point = match (args.get("lat").and_then(|v| v.as_f64()), args.get("lon").and_then(|v| v.as_f64())) {
        (Some(lat), Some(lon)) => {
            validate_lat_lon(lat, lon)?;
            let rad = args
                .get("radius_km")
                .and_then(|v| v.as_f64())
                .unwrap_or(25.0);
            if !(5.0..=200.0).contains(&rad) {
                return Err("radius_km must be in [5, 200]".to_owned());
            }
            Some((lat, lon, rad))
        }
        (None, None) => None,
        _ => return Err("lat and lon must be provided together".to_owned()),
    };

    let bbox = if let Some(arr) = args.get("bbox").and_then(|v| v.as_array()) {
        if arr.len() != 4 {
            return Err("bbox must be [min_lon, min_lat, max_lon, max_lat]".to_owned());
        }
        let (Some(min_lon), Some(min_lat), Some(max_lon), Some(max_lat)) = (
            arr[0].as_f64(),
            arr[1].as_f64(),
            arr[2].as_f64(),
            arr[3].as_f64(),
        ) else {
            return Err("bbox elements must be finite numbers".to_owned());
        };
        validate_lat_lon(min_lat, min_lon)?;
        validate_lat_lon(max_lat, max_lon)?;
        if max_lon < min_lon || max_lat < min_lat {
            return Err("bbox max coordinates must be >= min coordinates".to_owned());
        }
        Some([min_lon, min_lat, max_lon, max_lat])
    } else {
        None
    };

    let server_secs = now_epoch_secs();
    let mut meta = MetaBuilder::new(server_secs);
    meta.add_caveat(CAVEAT_HORIZON);
    if spatial_point.is_some() || bbox.is_some() {
        meta.add_caveat(CAVEAT_NO_ROAD_CLOSURES);
    }

    let Some(dir) = state.context_dir.as_deref() else {
        meta.record_missing("alerts-live");
        return Ok(json!({
            "cycle_id": null,
            "issued_utc": null,
            "total_matched": 0,
            "alerts": [],
            "meta": meta.build(),
        }));
    };
    let Some(loaded) = load_json_file::<AlertsLiveFile>(dir, "alerts-live.json") else {
        meta.record_missing("alerts-live");
        return Ok(json!({
            "cycle_id": null,
            "issued_utc": null,
            "total_matched": 0,
            "alerts": [],
            "meta": meta.build(),
        }));
    };
    meta.record_source(
        "alerts-live",
        loaded.data.issued_utc.as_deref(),
        loaded.mtime_utc.as_deref(),
        loaded.mtime_epoch_s,
        STALE_OBS_CADENCE_MIN,
        STALE_OBS_MIN,
    );

    // Optional reference points (river gauges + shelters) to enrich vague cluster labels
    let ref_points: Vec<(f64, f64, String)> = {
        let mut pts = Vec::new();
        if let Some(rf) = load_waterlevels_live(dir) {
            for st in rf.data.stations {
                let tag = match st.region {
                    Some(ref r) => format!("{} ({r})", st.name),
                    None => st.name,
                };
                pts.push((st.lat, st.lon, tag));
            }
        }
        if let Some(sf) = load_shelters_live(dir) {
            for sh in sf.data.shelters {
                let tag = match (&sh.district, &sh.region) {
                    (Some(d), Some(r)) => format!("{d}, {r}"),
                    (None, Some(r)) => format!("{} ({r})", sh.name),
                    _ => sh.name,
                };
                pts.push((sh.lat, sh.lon, tag));
            }
        }
        pts
    };

    let max_lead_min = (horizon_hours * 60.0).round() as i64;
    let mut dedup: HashMap<String, NormalizedAlert> = HashMap::new();

    for frame in &loaded.data.frames {
        let lead_min = frame
            .valid_ms
            .map(|ms| (ms / 1000 - server_secs) / 60)
            .or(frame.lead_min)
            .unwrap_or(0);
        if lead_min < -60 || lead_min > max_lead_min {
            continue;
        }
        let valid_utc = frame.valid_ms.and_then(|ms| format_utc_rfc3339(ms / 1000));
        for a in &frame.alerts {
            let tier_lc = a.tier.to_ascii_lowercase();
            if tier_filter != "all" && tier_lc != tier_filter {
                continue;
            }
            let ibf_tier_lc = a.ibf_tier.as_deref().map(str::to_ascii_lowercase);
            if ibf_tier_filter != "all" && ibf_tier_lc.as_deref() != Some(ibf_tier_filter.as_str()) {
                continue;
            }
            let alert_state = extract_alert_state(a.state.as_deref(), a.label.as_deref());
            let nearest_ref = ref_points
                .iter()
                .map(|(rlat, rlon, name)| (haversine_km(a.lat, a.lon, *rlat, *rlon), name))
                .filter(|(d, _)| *d <= 45.0)
                .min_by(|x, y| x.0.total_cmp(&y.0))
                .map(|(d, name)| format!("near {name} ({:.0} km)", d));

            if let Some(ref reg) = region_lc {
                // When alert has an explicit state, match against label/state/code only so
                // cross-border nearest_reference never misfiles a station under the wrong state.
                let matched_reg = if alert_state.is_some() {
                    matches_region_text(
                        reg,
                        &[a.label.as_deref(), alert_state.as_deref(), a.code.as_deref()],
                    )
                } else {
                    matches_region_text(
                        reg,
                        &[a.label.as_deref(), a.code.as_deref(), nearest_ref.as_deref()],
                    )
                };
                if !matched_reg {
                    continue;
                }
            }
            if let Some((qlat, qlon, qrad)) = spatial_point {
                let d = haversine_km(qlat, qlon, a.lat, a.lon);
                if d > qrad + a.radius_km {
                    continue;
                }
            }
            if let Some([min_lon, min_lat, max_lon, max_lat]) = bbox {
                let deg_pad = a.radius_km / 111.0;
                if a.lon < min_lon - deg_pad
                    || a.lon > max_lon + deg_pad
                    || a.lat < min_lat - deg_pad
                    || a.lat > max_lat + deg_pad
                {
                    continue;
                }
            }

            // Deduplicate by stable event_id when present, falling back to spatial 0.1-deg cell (~11 km).
            let key = a
                .event_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| format!("{:.1},{:.1}", a.lat, a.lon));
            let cand = NormalizedAlert {
                event_id: a.event_id.clone(),
                lat: a.lat,
                lon: a.lon,
                radius_km: a.radius_km,
                tier: tier_lc,
                ibf_tier: ibf_tier_lc,
                severity: a.severity.as_deref().map(str::to_ascii_lowercase),
                ibi_score: a.ibi_score.map(round2),
                runoff_q_mm: a.runoff_q_mm.map(round2),
                api_72h_mm: a.api_72h_mm.map(round2),
                hydro_escalated: a.hydro_escalated,
                hydro_status: a.hydro_status.as_deref().map(str::to_ascii_lowercase),
                trigger: a.trigger.clone(),
                source: frame.source.clone(),
                label: a.label.clone(),
                state: alert_state,
                nearest_reference: nearest_ref,
                code: a.code.clone(),
                valid_utc: valid_utc.clone(),
                lead_min,
                peak_mm_hr: a.peak_mm_hr.map(round2),
                peak_3h_mm: a.peak_3h_mm.map(round2),
                peak_6h_mm: a.peak_6h_mm.map(round2),
                peak_12h_mm: a.peak_12h_mm.map(round2),
                peak_24h_mm: a.peak_24h_mm.map(round2),
            };

            let replace = match dedup.get(&key) {
                None => true,
                Some(prev) => {
                    let r_new = ibf_tier_rank(cand.ibf_tier.as_deref(), &cand.tier);
                    let r_old = ibf_tier_rank(prev.ibf_tier.as_deref(), &prev.tier);
                    r_new > r_old
                        || (r_new == r_old
                            && cand.peak_mm_hr.unwrap_or(0.0) > prev.peak_mm_hr.unwrap_or(0.0))
                }
            };
            if replace {
                dedup.insert(key, cand);
            }
        }
    }

    let mut list: Vec<NormalizedAlert> = dedup.into_values().collect();
    list.sort_by(|a, b| {
        ibf_tier_rank(b.ibf_tier.as_deref(), &b.tier)
            .cmp(&ibf_tier_rank(a.ibf_tier.as_deref(), &a.tier))
            .then_with(|| {
                b.peak_mm_hr
                    .unwrap_or(0.0)
                    .total_cmp(&a.peak_mm_hr.unwrap_or(0.0))
            })
            .then_with(|| a.lead_min.cmp(&b.lead_min))
    });
    let total_matched = list.len();
    list.truncate(limit);

    Ok(json!({
        "cycle_id": loaded.data.cycle_id,
        "issued_utc": loaded.data.issued_utc.or(loaded.mtime_utc),
        "total_matched": total_matched,
        "alerts": list,
        "meta": meta.build(),
    }))
}

fn tool_get_river_status(state: &ApiState, args: Value) -> Result<Value, String> {
    let region_lc = args
        .get("region")
        .and_then(value_as_nonempty_str)
        .map(|s| s.to_ascii_lowercase());
    let include_tide = args
        .get("include_tide")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let spatial = match (
        args.get("lat").and_then(|v| v.as_f64()),
        args.get("lon").and_then(|v| v.as_f64()),
    ) {
        (Some(lat), Some(lon)) => {
            validate_lat_lon(lat, lon)?;
            let rad = args
                .get("radius_km")
                .and_then(|v| v.as_f64())
                .unwrap_or(25.0);
            if !(5.0..=200.0).contains(&rad) {
                return Err("radius_km must be in [5, 200]".to_owned());
            }
            Some((lat, lon, rad))
        }
        (None, None) => None,
        _ => return Err("lat and lon must be provided together".to_owned()),
    };

    let default_min = if spatial.is_some() { "all" } else { "alert" };
    let min_status = args
        .get("min_status")
        .and_then(|v| v.as_str())
        .unwrap_or(default_min)
        .to_ascii_lowercase();
    if !matches!(min_status.as_str(), "all" | "alert" | "warning" | "danger") {
        return Err("min_status must be 'all', 'alert', 'warning', or 'danger'".to_owned());
    }
    let min_rank = match min_status.as_str() {
        "danger" => 3,
        "warning" => 2,
        "alert" => 1,
        _ => 0,
    };
    let limit = args
        .get("limit")
        .and_then(|v| v.as_u64())
        .and_then(|v| usize::try_from(v).ok())
        .unwrap_or(25)
        .clamp(1, 100);

    let server_secs = now_epoch_secs();
    let mut meta = MetaBuilder::new(server_secs);
    let dir = state.context_dir.as_deref();
    if !is_river_stage_forecast_verified(dir) {
        meta.add_caveat(CAVEAT_GATED_CREST);
    }

    let Some(loaded) = dir.and_then(load_waterlevels_live) else {
        meta.record_missing("waterlevels-live");
        return Ok(json!({
            "counts": { "total": 0, "normal": 0, "alert": 0, "warning": 0, "danger": 0 },
            "stations": [],
            "meta": meta.build(),
        }));
    };
    meta.record_source(
        "waterlevels-live",
        loaded.data.fetched_utc.as_deref(),
        loaded.mtime_utc.as_deref(),
        loaded.mtime_epoch_s,
        STALE_OBS_CADENCE_MIN,
        STALE_OBS_MIN,
    );

    let (mut c_total, mut c_normal, mut c_alert, mut c_warn, mut c_danger) = (0, 0, 0, 0, 0);
    let mut matched: Vec<(Option<f64>, &NormalizedRiverStation)> = Vec::new();

    for st in &loaded.data.stations {
        if !include_tide && st.kind == "tide" {
            continue;
        }
        if let Some(ref reg) = region_lc
            && !matches_region_text(
                reg,
                &[
                    st.region.as_deref(),
                    st.state_code.as_deref(),
                    st.district.as_deref(),
                    st.main_basin.as_deref(),
                    st.river.as_deref(),
                    Some(st.name.as_str()),
                ],
            )
        {
            continue;
        }
        let dist = if let Some((qlat, qlon, qrad)) = spatial {
            let d = haversine_km(qlat, qlon, st.lat, st.lon);
            if d > qrad {
                continue;
            }
            Some(d)
        } else {
            None
        };

        c_total += 1;
        let rank = river_status_rank(&st.status);
        match rank {
            3 => c_danger += 1,
            2 => c_warn += 1,
            1 => c_alert += 1,
            _ => c_normal += 1,
        }
        if rank >= min_rank {
            matched.push((dist, st));
        }
    }

    if spatial.is_some() {
        matched.sort_by(|a, b| {
            a.0.unwrap_or(f64::MAX)
                .total_cmp(&b.0.unwrap_or(f64::MAX))
                .then_with(|| river_status_rank(&b.1.status).cmp(&river_status_rank(&a.1.status)))
        });
    } else {
        matched.sort_by(|a, b| {
            let ra = river_status_rank(&a.1.status);
            let rb = river_status_rank(&b.1.status);
            let ma = a.1.alert_m.map(|t| a.1.level_m - t).unwrap_or(-999.0);
            let mb = b.1.alert_m.map(|t| b.1.level_m - t).unwrap_or(-999.0);
            rb.cmp(&ra).then_with(|| mb.total_cmp(&ma))
        });
    }

    let stations_out: Vec<Value> = matched
        .into_iter()
        .take(limit)
        .map(|(dist, st)| {
            let margin = st.alert_m.map(|t| round2(st.level_m - t));
            let mut obj = Map::new();
            if let Some(ref sid) = st.station_id {
                obj.insert("station_id".to_owned(), json!(sid));
            }
            obj.insert("name".to_owned(), json!(st.name));
            if let Some(ref r) = st.region {
                obj.insert("region".to_owned(), json!(r));
            }
            if let Some(ref d) = st.district {
                obj.insert("district".to_owned(), json!(d));
            }
            if let Some(ref mb) = st.main_basin {
                obj.insert("main_basin".to_owned(), json!(mb));
            }
            if let Some(ref rv) = st.river {
                obj.insert("river".to_owned(), json!(rv));
            }
            obj.insert("lat".to_owned(), json!(st.lat));
            obj.insert("lon".to_owned(), json!(st.lon));
            obj.insert("kind".to_owned(), json!(st.kind));
            obj.insert("status".to_owned(), json!(st.status));
            obj.insert("level_m".to_owned(), json!(round2(st.level_m)));
            obj.insert("normal_m".to_owned(), json!(st.normal_m));
            obj.insert("alert_m".to_owned(), json!(st.alert_m));
            obj.insert("warning_m".to_owned(), json!(st.warning_m));
            obj.insert("danger_m".to_owned(), json!(st.danger_m));
            obj.insert("margin_above_alert_m".to_owned(), json!(margin));
            obj.insert("trend".to_owned(), json!(st.trend));
            obj.insert("delta_1h_m".to_owned(), json!(st.delta_1h_m));
            obj.insert("delta_3h_m".to_owned(), json!(st.delta_3h_m));
            obj.insert("updated_utc".to_owned(), json!(st.updated_utc));
            if let Some(d) = dist {
                obj.insert("distance_km".to_owned(), json!(round1(d)));
            }
            Value::Object(obj)
        })
        .collect();

    Ok(json!({
        "counts": {
            "total": c_total,
            "normal": c_normal,
            "alert": c_alert,
            "warning": c_warn,
            "danger": c_danger,
        },
        "stations": stations_out,
        "meta": meta.build(),
    }))
}

fn tool_get_storm_outlook(state: &ApiState, args: Value) -> Result<Value, String> {
    let lat = args
        .get("lat")
        .and_then(|v| v.as_f64())
        .ok_or_else(|| "missing numeric lat".to_owned())?;
    let lon = args
        .get("lon")
        .and_then(|v| v.as_f64())
        .ok_or_else(|| "missing numeric lon".to_owned())?;
    validate_lat_lon(lat, lon)?;
    let horizon_hours = args
        .get("horizon_hours")
        .and_then(|v| v.as_u64())
        .and_then(|v| u32::try_from(v).ok())
        .unwrap_or(24);
    if !(3..=72).contains(&horizon_hours) {
        return Err("horizon_hours must be in [3, 72]".to_owned());
    }
    let include_thermo = args
        .get("include_thermo")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    let server_secs = now_epoch_secs();
    let mut meta = MetaBuilder::new(server_secs);
    meta.add_caveat(CAVEAT_HORIZON);

    let dir = state.context_dir.as_deref();
    let (elev_m, grad) = dir
        .map(|d| sample_elevation_and_grad(d, lat, lon))
        .unwrap_or((None, None));

    let mut steps: Vec<SampledStep> = Vec::new();
    let mut max_radar_lead_h: Option<f64> = None;
    if let Some(rd) = resolve_weather_regional_dir(state)
        && let Some(rr) = sample_radar_domain(&rd, &state.weather_cache, lat, lon, server_secs)
    {
        meta.record_source(
            "radar-2km",
            rr.issued_utc.as_deref(),
            rr.mtime_utc.as_deref(),
            rr.mtime_epoch_s,
            STALE_OBS_CADENCE_MIN,
            STALE_OBS_MIN,
        );
        for s in rr.steps {
            if s.lead_h >= -1.0 && s.lead_h <= f64::from(horizon_hours) {
                max_radar_lead_h = Some(max_radar_lead_h.map_or(s.lead_h, |m| m.max(s.lead_h)));
                steps.push(s);
            }
        }
    } else {
        meta.record_missing("radar-2km");
    }

    if let Some(wd) = resolve_weather_global_dir(state)
        && let Some(nr) = sample_global_nwp(
            &wd,
            &state.weather_cache,
            lat,
            lon,
            horizon_hours,
            grad,
            server_secs,
        )
    {
        meta.record_source(
            "weather-global",
            Some(nr.freshness_utc.as_str()),
            nr.mtime_utc.as_deref(),
            nr.mtime_epoch_s,
            STALE_NWP_CADENCE_MIN,
            STALE_NWP_MIN,
        );
        meta.enrich_source_extras(
            "weather-global",
            None,
            Some(nr.run_utc.as_str()),
            nr.next_expected_update_utc.as_deref(),
        );
        for s in nr.steps {
            if let Some(max_r) = max_radar_lead_h
                && s.lead_h <= max_r + 0.5
            {
                continue;
            }
            if s.lead_h >= 0.0 && s.lead_h <= f64::from(horizon_hours) {
                steps.push(s);
            }
        }
    } else {
        meta.record_missing("weather-global");
    }

    steps.sort_by_key(|a| a.valid_secs);
    let steps_out: Vec<Value> = steps
        .into_iter()
        .map(|s| {
            let mut obj = Map::new();
            obj.insert(
                "valid_utc".to_owned(),
                json!(format_utc_rfc3339(s.valid_secs).unwrap_or_default()),
            );
            obj.insert("lead_h".to_owned(), json!(round1(s.lead_h)));
            obj.insert("source".to_owned(), json!(s.source));
            obj.insert("rain_mm_hr".to_owned(), json!(round2(s.rain_mm_hr)));
            obj.insert(
                "intensity_band".to_owned(),
                json!(intensity_band(s.rain_mm_hr)),
            );
            if let Some(p90) = s.p90_mm_hr {
                obj.insert("p90_mm_hr".to_owned(), json!(round2(p90)));
                obj.insert(
                    "p90_local_peak_mm_hr".to_owned(),
                    json!(round1(p90_local_peak(p90))),
                );
            }
            if let Some(ws) = s.wind_speed_ms {
                obj.insert("wind_speed_ms".to_owned(), json!(round1(ws)));
            }
            if let Some(wd) = s.wind_dir_deg {
                obj.insert("wind_dir_deg".to_owned(), json!(wd.round()));
            }
            if let Some(cp) = s.convective_potential {
                obj.insert("convective_potential".to_owned(), json!(cp));
            }
            if include_thermo {
                obj.insert("mucape_j_kg".to_owned(), json!(s.mucape_j_kg.map(round1)));
                obj.insert("tcwv_mm".to_owned(), json!(s.tcwv_mm.map(round1)));
                obj.insert("cin_j_kg".to_owned(), json!(s.cin_j_kg.map(round1)));
                obj.insert("w_oro_proxy".to_owned(), json!(s.w_oro_proxy.map(round2)));
            }
            Value::Object(obj)
        })
        .collect();

    Ok(json!({
        "elevation_m": elev_m.map(round1),
        "steps": steps_out,
        "meta": meta.build(),
    }))
}

fn tool_list_relief_centers(state: &ApiState, args: Value) -> Result<Value, String> {
    let region_lc = args
        .get("region")
        .and_then(value_as_nonempty_str)
        .map(|s| s.to_ascii_lowercase());
    let only_with_space = args
        .get("only_with_space")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let spatial = match (
        args.get("lat").and_then(|v| v.as_f64()),
        args.get("lon").and_then(|v| v.as_f64()),
    ) {
        (Some(lat), Some(lon)) => {
            validate_lat_lon(lat, lon)?;
            let rad = args
                .get("radius_km")
                .and_then(|v| v.as_f64())
                .unwrap_or(50.0);
            if !(5.0..=200.0).contains(&rad) {
                return Err("radius_km must be in [5, 200]".to_owned());
            }
            Some((lat, lon, rad))
        }
        (None, None) => None,
        _ => return Err("lat and lon must be provided together".to_owned()),
    };
    let limit = args
        .get("limit")
        .and_then(|v| v.as_u64())
        .and_then(|v| usize::try_from(v).ok())
        .unwrap_or(25)
        .clamp(1, 100);

    let server_secs = now_epoch_secs();
    let mut meta = MetaBuilder::new(server_secs);

    let Some(loaded) = state.context_dir.as_deref().and_then(load_shelters_live) else {
        meta.record_missing("shelters-live");
        return Ok(json!({
            "total_open": 0,
            "total_occupants": 0,
            "shelters": [],
            "meta": meta.build(),
        }));
    };
    meta.record_source(
        "shelters-live",
        loaded.data.fetched_utc.as_deref(),
        loaded.mtime_utc.as_deref(),
        loaded.mtime_epoch_s,
        STALE_SHELTERS_CADENCE_MIN,
        STALE_SHELTERS_MIN,
    );
    meta.enrich_source_extras(
        "shelters-live",
        loaded.data.last_changed_utc.as_deref(),
        None,
        None,
    );

    let mut matched: Vec<(Option<f64>, &NormalizedShelter)> = Vec::new();
    for sh in &loaded.data.shelters {
        if let Some(ref reg) = region_lc
            && !matches_region_text(
                reg,
                &[
                    sh.region.as_deref(),
                    sh.district.as_deref(),
                    Some(sh.name.as_str()),
                ],
            )
        {
            continue;
        }
        if only_with_space && !sh.capacity_pct.is_some_and(|pct| pct < 95.0) {
            continue;
        }
        let dist = if let Some((qlat, qlon, qrad)) = spatial {
            let d = haversine_km(qlat, qlon, sh.lat, sh.lon);
            if d > qrad {
                continue;
            }
            Some(d)
        } else {
            None
        };
        matched.push((dist, sh));
    }

    if spatial.is_some() {
        matched.sort_by(|a, b| a.0.unwrap_or(f64::MAX).total_cmp(&b.0.unwrap_or(f64::MAX)));
    } else {
        matched.sort_by_key(|a| std::cmp::Reverse(a.1.occupants));
    }

    let total_open = matched.len();
    let total_occupants: u64 = matched.iter().map(|(_, s)| s.occupants).sum();

    let shelters_out: Vec<Value> = matched
        .into_iter()
        .take(limit)
        .map(|(dist, sh)| {
            let mut obj = Map::new();
            obj.insert("name".to_owned(), json!(sh.name));
            obj.insert("region".to_owned(), json!(sh.region));
            obj.insert("district".to_owned(), json!(sh.district));
            obj.insert("lat".to_owned(), json!(sh.lat));
            obj.insert("lon".to_owned(), json!(sh.lon));
            obj.insert("occupants".to_owned(), json!(sh.occupants));
            obj.insert("families".to_owned(), json!(sh.families));
            obj.insert("capacity_pct".to_owned(), json!(sh.capacity_pct));
            obj.insert("hazard".to_owned(), json!(sh.hazard));
            if let Some(d) = dist {
                obj.insert("distance_km".to_owned(), json!(round1(d)));
            }
            Value::Object(obj)
        })
        .collect();

    Ok(json!({
        "total_open": total_open,
        "total_occupants": total_occupants,
        "last_changed_utc": loaded.data.last_changed_utc,
        "shelters": shelters_out,
        "meta": meta.build(),
    }))
}

fn tool_get_area_briefing(state: &ApiState, args: Value) -> Result<Value, String> {
    let region = args.get("region").and_then(value_as_nonempty_str);
    if let Some(ref r) = region
        && r.len() < 2
    {
        return Err("region must be at least 2 characters".to_owned());
    }
    let spatial = match (
        args.get("lat").and_then(|v| v.as_f64()),
        args.get("lon").and_then(|v| v.as_f64()),
    ) {
        (Some(lat), Some(lon)) => {
            validate_lat_lon(lat, lon)?;
            let rad = args
                .get("radius_km")
                .and_then(|v| v.as_f64())
                .unwrap_or(25.0);
            if !(5.0..=100.0).contains(&rad) {
                return Err("radius_km must be in [5, 100]".to_owned());
            }
            Some((lat, lon, rad))
        }
        (None, None) => None,
        _ => return Err("lat and lon must be provided together".to_owned()),
    };
    if region.is_none() && spatial.is_none() {
        return Err("provide region or (lat, lon)".to_owned());
    }
    let horizon_hours = args
        .get("horizon_hours")
        .and_then(|v| v.as_f64())
        .unwrap_or(24.0);
    if !(1.0..=48.0).contains(&horizon_hours) {
        return Err("horizon_hours must be in [1, 48]".to_owned());
    }

    let mut alert_args = Map::new();
    let mut river_args = Map::new();
    let mut shelter_args = Map::new();
    alert_args.insert("horizon_hours".to_owned(), json!(horizon_hours.min(24.0)));
    alert_args.insert("limit".to_owned(), json!(10));
    river_args.insert("min_status".to_owned(), json!("alert"));
    river_args.insert("limit".to_owned(), json!(10));
    shelter_args.insert("limit".to_owned(), json!(10));

    if let Some(ref reg) = region {
        alert_args.insert("region".to_owned(), json!(reg));
        river_args.insert("region".to_owned(), json!(reg));
        shelter_args.insert("region".to_owned(), json!(reg));
    }
    if let Some((lat, lon, rad)) = spatial {
        alert_args.insert("lat".to_owned(), json!(lat));
        alert_args.insert("lon".to_owned(), json!(lon));
        alert_args.insert("radius_km".to_owned(), json!(rad));
        river_args.insert("lat".to_owned(), json!(lat));
        river_args.insert("lon".to_owned(), json!(lon));
        river_args.insert("radius_km".to_owned(), json!(rad));
        shelter_args.insert("lat".to_owned(), json!(lat));
        shelter_args.insert("lon".to_owned(), json!(lon));
        shelter_args.insert("radius_km".to_owned(), json!(rad));
    }

    let alerts_res = tool_list_active_alerts(state, Value::Object(alert_args))?;
    let rivers_res = tool_get_river_status(state, Value::Object(river_args))?;
    let shelters_res = tool_list_relief_centers(state, Value::Object(shelter_args))?;

    // Resolve centroid for +4..+48h outlook_windows
    let centroid: Option<(f64, f64)> = spatial
        .map(|(lat, lon, _)| (lat, lon))
        .or_else(|| {
            let reg_lc = region.as_deref()?.to_ascii_lowercase();
            state
                .config
                .presets
                .iter()
                .find(|p| p.name.to_ascii_lowercase().contains(&reg_lc))
                .map(|p| (p.lat, p.lon))
        })
        .or_else(|| {
            let mut pts = Vec::new();
            for arr in [
                alerts_res.get("alerts").and_then(|v| v.as_array()),
                rivers_res.get("stations").and_then(|v| v.as_array()),
                shelters_res.get("shelters").and_then(|v| v.as_array()),
            ]
            .into_iter()
            .flatten()
            {
                for item in arr {
                    if let (Some(la), Some(lo)) = (
                        item.get("lat").and_then(|v| v.as_f64()),
                        item.get("lon").and_then(|v| v.as_f64()),
                    ) {
                        pts.push((la, lo));
                    }
                }
            }
            if pts.is_empty() {
                None
            } else {
                let n = pts.len() as f64;
                let la = pts.iter().map(|p| p.0).sum::<f64>() / n;
                let lo = pts.iter().map(|p| p.1).sum::<f64>() / n;
                Some((la, lo))
            }
        });

    let (outlook_windows, physical_context, synoptic_context, centroid_meta) =
        if let Some((clat, clon)) = centroid {
            let sv = tool_get_site_verdict(state, json!({ "lat": clat, "lon": clon }))?;
            (
                sv.get("outlook_windows").cloned().unwrap_or_else(|| json!([])),
                sv.get("physical_context").cloned().unwrap_or(Value::Null),
                sv.get("synoptic_context").cloned().unwrap_or(Value::Null),
                sv.get("meta").cloned(),
            )
        } else {
            (json!([]), Value::Null, Value::Null, None)
        };

    let meta_out = centroid_meta.unwrap_or_else(|| {
        let mut merged = MetaBuilder::new(now_epoch_secs());
        for sub in [&alerts_res, &rivers_res, &shelters_res] {
            if let Some(srcs) = sub
                .get("meta")
                .and_then(|m| m.get("sources"))
                .and_then(|v| v.as_array())
            {
                for s in srcs {
                    if let Some(name) = s.get("name").and_then(|v| v.as_str()) {
                        let issued = s.get("issued_utc").and_then(|v| v.as_str());
                        let last_fetched = s.get("last_fetched_utc").and_then(|v| v.as_str());
                        let last_changed = s.get("last_changed_utc").and_then(|v| v.as_str());
                        let model_run = s.get("model_run_utc").and_then(|v| v.as_str());
                        let next_upd = s.get("next_expected_update_utc").and_then(|v| v.as_str());
                        let age = s.get("age_min").and_then(|v| v.as_i64());
                        let stale = s.get("stale").and_then(|v| v.as_bool()).unwrap_or(false);
                        let cadence = s
                            .get("expected_cadence_min")
                            .and_then(|v| v.as_i64())
                            .unwrap_or(STALE_OBS_CADENCE_MIN);
                        let delayed = s
                            .get("delayed_after_min")
                            .and_then(|v| v.as_i64())
                            .unwrap_or(STALE_OBS_MIN);
                        let freshness = classify_freshness(age, cadence, delayed);
                        if !merged.sources.iter().any(|x| x.name == name) {
                            merged.sources.push(SourceProvenance {
                                name: name.to_owned(),
                                issued_utc: issued.map(str::to_owned),
                                last_fetched_utc: last_fetched.map(str::to_owned),
                                last_changed_utc: last_changed.map(str::to_owned),
                                model_run_utc: model_run.map(str::to_owned),
                                next_expected_update_utc: next_upd.map(str::to_owned),
                                age_min: age,
                                freshness,
                                expected_cadence_min: cadence,
                                delayed_after_min: delayed,
                                stale,
                            });
                        }
                    }
                }
            }
            if let Some(miss) = sub
                .get("meta")
                .and_then(|m| m.get("missing_sources"))
                .and_then(|v| v.as_array())
            {
                for m in miss {
                    if let Some(name) = m.as_str() {
                        merged.record_missing(name);
                    }
                }
            }
            if let Some(cavs) = sub
                .get("meta")
                .and_then(|m| m.get("caveats"))
                .and_then(|v| v.as_array())
            {
                for c in cavs {
                    if let Some(txt) = c.as_str() {
                        merged.add_caveat(txt);
                    }
                }
            }
        }
        merged.build()
    });

    let elevated_rivers_count = rivers_res
        .get("counts")
        .map(|c| {
            c.get("alert").and_then(|v| v.as_u64()).unwrap_or(0)
                + c.get("warning").and_then(|v| v.as_u64()).unwrap_or(0)
                + c.get("danger").and_then(|v| v.as_u64()).unwrap_or(0)
        })
        .unwrap_or(0);

    Ok(json!({
        "query": {
            "region": region,
            "lat": spatial.map(|s| s.0),
            "lon": spatial.map(|s| s.1),
            "radius_km": spatial.map(|s| s.2),
            "horizon_hours": horizon_hours,
        },
        "summary_counts": {
            "active_alerts": alerts_res.get("total_matched").and_then(|v| v.as_u64()).unwrap_or(0),
            "elevated_rivers": elevated_rivers_count,
            "open_shelters": shelters_res.get("total_open").and_then(|v| v.as_u64()).unwrap_or(0),
            "total_occupants": shelters_res.get("total_occupants").and_then(|v| v.as_u64()).unwrap_or(0),
        },
        "physical_context": physical_context,
        "synoptic_context": synoptic_context,
        "outlook_windows": outlook_windows,
        "top_alerts": alerts_res.get("alerts").cloned().unwrap_or_else(|| json!([])),
        "elevated_rivers": rivers_res.get("stations").cloned().unwrap_or_else(|| json!([])),
        "open_shelters": shelters_res.get("shelters").cloned().unwrap_or_else(|| json!([])),
        "meta": meta_out,
    }))
}

fn valid_annotation_color(color: &str) -> bool {
    let lc = color.trim().to_ascii_lowercase();
    if matches!(lc.as_str(), "red" | "amber" | "blue" | "green" | "purple") {
        return true;
    }
    lc.len() == 7
        && lc.starts_with('#')
        && lc[1..].bytes().all(|b| b.is_ascii_hexdigit())
}

fn base64url_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    let mut i = 0usize;
    while i < input.len() {
        let b0 = input[i];
        let b1 = *input.get(i + 1).unwrap_or(&0);
        let b2 = *input.get(i + 2).unwrap_or(&0);
        let n = (u32::from(b0) << 16) | (u32::from(b1) << 8) | u32::from(b2);
        out.push(char::from(TABLE[((n >> 18) & 63) as usize]));
        out.push(char::from(TABLE[((n >> 12) & 63) as usize]));
        if i + 1 < input.len() {
            out.push(char::from(TABLE[((n >> 6) & 63) as usize]));
        }
        if i + 2 < input.len() {
            out.push(char::from(TABLE[(n & 63) as usize]));
        }
        i += 3;
    }
    out
}

fn url_encode_component(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~' | b',') {
            out.push(char::from(b));
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn tool_build_map_link(state: &ApiState, args: Value) -> Result<Value, String> {
    let lat = args
        .get("lat")
        .and_then(|v| v.as_f64())
        .ok_or_else(|| "missing numeric lat".to_owned())?;
    let lon = args
        .get("lon")
        .and_then(|v| v.as_f64())
        .ok_or_else(|| "missing numeric lon".to_owned())?;
    validate_lat_lon(lat, lon)?;
    let zoom = args.get("zoom").and_then(|v| v.as_f64()).unwrap_or(9.5);
    if !zoom.is_finite() || !(4.0..=16.0).contains(&zoom) {
        return Err("zoom must be in [4, 16]".to_owned());
    }

    let valid_layers = [
        "flood",
        "alerts",
        "rain_wind",
        "rivers",
        "shelters",
        "channels",
        "synoptic",
    ];
    let mut layers: Vec<String> = Vec::new();
    if let Some(arr) = args.get("layers").and_then(|v| v.as_array()) {
        for item in arr {
            let Some(l) = item.as_str() else {
                return Err("layers entries must be strings".to_owned());
            };
            if !valid_layers.contains(&l) {
                return Err(format!("unknown layer '{l}'; valid layers: {valid_layers:?}"));
            }
            if !layers.iter().any(|x| x == l) {
                layers.push(l.to_owned());
            }
        }
    }

    let time_utc = args.get("time_utc").and_then(value_as_nonempty_str);
    if let Some(ref t) = time_utc
        && parse_utc_rfc3339_secs(t).is_none()
    {
        return Err(format!("invalid time_utc '{t}'; must be RFC 3339 ISO-8601"));
    }

    let mut validated_anns: Vec<Value> = Vec::new();
    if let Some(arr) = args.get("annotations").and_then(|v| v.as_array()) {
        if arr.len() > 12 {
            return Err("annotations supports at most 12 items".to_owned());
        }
        for item in arr {
            let kind = item
                .get("type")
                .and_then(|v| v.as_str())
                .ok_or_else(|| "each annotation requires type ('circle'|'arrow'|'pin')".to_owned())?;
            if let Some(cv) = item.get("color") {
                let Some(c) = cv.as_str() else {
                    return Err("annotation color must be a string".to_owned());
                };
                if !valid_annotation_color(c) {
                    return Err(format!(
                        "invalid annotation color '{c}'; use red|amber|blue|green|purple or #RRGGBB"
                    ));
                }
            }
            if let Some(lv) = item.get("label") {
                let Some(lbl) = lv.as_str() else {
                    return Err("annotation label must be a string".to_owned());
                };
                if lbl.chars().count() > 60 {
                    return Err("annotation label must be <= 60 characters".to_owned());
                }
            }
            match kind {
                "circle" => {
                    let alat = item
                        .get("lat")
                        .and_then(|v| v.as_f64())
                        .ok_or_else(|| "circle requires lat".to_owned())?;
                    let alon = item
                        .get("lon")
                        .and_then(|v| v.as_f64())
                        .ok_or_else(|| "circle requires lon".to_owned())?;
                    let rad = item
                        .get("radius_km")
                        .and_then(|v| v.as_f64())
                        .ok_or_else(|| "circle requires radius_km".to_owned())?;
                    validate_lat_lon(alat, alon)?;
                    if !rad.is_finite() || !(0.1..=250.0).contains(&rad) {
                        return Err("circle radius_km must be in [0.1, 250]".to_owned());
                    }
                }
                "pin" => {
                    let alat = item
                        .get("lat")
                        .and_then(|v| v.as_f64())
                        .ok_or_else(|| "pin requires lat".to_owned())?;
                    let alon = item
                        .get("lon")
                        .and_then(|v| v.as_f64())
                        .ok_or_else(|| "pin requires lon".to_owned())?;
                    validate_lat_lon(alat, alon)?;
                }
                "arrow" => {
                    let fla = item
                        .get("from_lat")
                        .and_then(|v| v.as_f64())
                        .ok_or_else(|| "arrow requires from_lat".to_owned())?;
                    let flo = item
                        .get("from_lon")
                        .and_then(|v| v.as_f64())
                        .ok_or_else(|| "arrow requires from_lon".to_owned())?;
                    let tla = item
                        .get("to_lat")
                        .and_then(|v| v.as_f64())
                        .ok_or_else(|| "arrow requires to_lat".to_owned())?;
                    let tlo = item
                        .get("to_lon")
                        .and_then(|v| v.as_f64())
                        .ok_or_else(|| "arrow requires to_lon".to_owned())?;
                    validate_lat_lon(fla, flo)?;
                    validate_lat_lon(tla, tlo)?;
                }
                other => {
                    return Err(format!(
                        "unsupported annotation type '{other}'; use circle, arrow, or pin"
                    ));
                }
            }
            validated_anns.push(item.clone());
        }
    }

    let base = state
        .config
        .public_base_url
        .as_deref()
        .map(|s| s.trim().trim_end_matches('/'))
        .filter(|s| !s.is_empty())
        .unwrap_or("http://localhost:8080");

    let mut url = format!("{base}/?tab=live&lat={lat:.5}&lon={lon:.5}&z={zoom:.1}");
    if !layers.is_empty() {
        url.push_str("&layers=");
        url.push_str(&url_encode_component(&layers.join(",")));
    }
    if let Some(ref t) = time_utc {
        url.push_str("&t=");
        url.push_str(&url_encode_component(t));
    }
    if !validated_anns.is_empty() {
        let raw_json = serde_json::to_vec(&validated_anns)
            .map_err(|e| format!("failed to serialize annotations: {e}"))?;
        let encoded = base64url_encode(&raw_json);
        if encoded.len() > MAX_ANN_ENCODED_BYTES {
            return Err(format!(
                "encoded annotations length {} exceeds {} byte limit; reduce count or label length",
                encoded.len(),
                MAX_ANN_ENCODED_BYTES
            ));
        }
        url.push_str("&ann=");
        url.push_str(&encoded);
    }

    let server_secs = now_epoch_secs();
    let meta = MetaBuilder::new(server_secs);

    Ok(json!({
        "url": url,
        "viewport": { "lat": lat, "lon": lon, "zoom": zoom },
        "layers": layers,
        "time_utc": time_utc,
        "annotation_count": validated_anns.len(),
        "meta": meta.build(),
    }))
}

fn tool_list_storm_systems(state: &ApiState, args: Value) -> Result<Value, String> {
    let name_filter_lc = args
        .get("name")
        .and_then(value_as_nonempty_str)
        .map(|s| s.to_ascii_lowercase());
    let spatial = match (
        args.get("lat").and_then(|v| v.as_f64()),
        args.get("lon").and_then(|v| v.as_f64()),
    ) {
        (Some(lat), Some(lon)) => {
            validate_lat_lon(lat, lon)?;
            let rad = args
                .get("radius_km")
                .and_then(|v| v.as_f64())
                .unwrap_or(1500.0);
            if !(200.0..=4000.0).contains(&rad) {
                return Err("radius_km must be in [200, 4000]".to_owned());
            }
            Some((lat, lon, rad))
        }
        (None, None) => None,
        _ => return Err("lat and lon must be provided together".to_owned()),
    };

    let bbox = if let Some(arr) = args.get("bbox").and_then(|v| v.as_array()) {
        if arr.len() != 4 {
            return Err("bbox must be [min_lon, min_lat, max_lon, max_lat]".to_owned());
        }
        let (Some(min_lon), Some(min_lat), Some(max_lon), Some(max_lat)) = (
            arr[0].as_f64(),
            arr[1].as_f64(),
            arr[2].as_f64(),
            arr[3].as_f64(),
        ) else {
            return Err("bbox elements must be finite numbers".to_owned());
        };
        validate_lat_lon(min_lat, min_lon)?;
        validate_lat_lon(max_lat, max_lon)?;
        if max_lon < min_lon || max_lat < min_lat {
            return Err("bbox max coordinates must be >= min coordinates".to_owned());
        }
        Some([min_lon, min_lat, max_lon, max_lat])
    } else {
        None
    };

    let min_class = args
        .get("min_class")
        .and_then(|v| v.as_str())
        .unwrap_or(if name_filter_lc.is_some() {
            "all"
        } else {
            "depression"
        })
        .to_ascii_lowercase();
    let min_rank = match min_class.as_str() {
        "cyclone" => 3,
        "depression" => 2,
        "low" | "all" => 1,
        _ => return Err("min_class must be 'all', 'low', 'depression', or 'cyclone'".to_owned()),
    };
    let horizon_hours = args
        .get("horizon_hours")
        .and_then(|v| v.as_u64())
        .unwrap_or(72);
    if !(6..=120).contains(&horizon_hours) {
        return Err("horizon_hours must be in [6, 120]".to_owned());
    }
    let include_mz = args
        .get("include_moisture_zones")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    let limit = args
        .get("limit")
        .and_then(|v| v.as_u64())
        .and_then(|v| usize::try_from(v).ok())
        .unwrap_or(10)
        .clamp(1, 20);

    let server_secs = now_epoch_secs();
    let mut meta = MetaBuilder::new(server_secs);
    meta.add_caveat(
        "Synoptic tracks (+4..+120h) come from 0.25-deg global NWP and carry growing track uncertainty beyond +48h (Watch/Outlook only).",
    );

    let Some(wdir) = resolve_weather_global_dir(state) else {
        meta.record_missing("synoptic-systems");
        return Ok(json!({
            "run_utc": null,
            "total_matched": 0,
            "vortices": [],
            "moisture_zones": [],
            "meta": meta.build(),
        }));
    };
    let Some(syn) = load_synoptic_cached(&wdir) else {
        meta.record_missing("synoptic-systems");
        return Ok(json!({
            "run_utc": null,
            "total_matched": 0,
            "vortices": [],
            "moisture_zones": [],
            "meta": meta.build(),
        }));
    };
    let syn_fresh_utc = syn
        .data
        .agencies_updated_utc
        .as_deref()
        .or(syn.data.run_utc.as_deref());
    meta.record_source(
        "synoptic-systems",
        syn_fresh_utc,
        syn.mtime_utc.as_deref(),
        syn.mtime_epoch_s,
        STALE_SYNOPTIC_CADENCE_MIN,
        STALE_SYNOPTIC_MIN,
    );
    meta.enrich_source_extras("synoptic-systems", None, syn.data.run_utc.as_deref(), None);

    let run_secs = syn
        .data
        .run_utc
        .as_deref()
        .and_then(parse_utc_rfc3339_secs)
        .or(syn.mtime_epoch_s)
        .unwrap_or(server_secs);
    let ref_point = spatial
        .map(|(la, lo, _)| (la, lo))
        .or_else(|| bbox.map(|b| ((b[1] + b[3]) * 0.5, (b[0] + b[2]) * 0.5)))
        .unwrap_or((state.config.default_view.lat, state.config.default_view.lon));

    let mut matched: Vec<VortexEval> = syn
        .data
        .vortices
        .iter()
        .filter(|v| vortex_class_rank(&v.intensity_class) >= min_rank)
        .filter(|v| {
            let Some(ref needle) = name_filter_lc else {
                return true;
            };
            matches_region_text(needle, &[v.name.as_deref(), Some(v.track_id.as_str())])
        })
        .filter_map(|v| {
            let eval = evaluate_vortex_for_point(
                v,
                run_secs,
                server_secs,
                ref_point.0,
                ref_point.1,
                horizon_hours as f64,
                true,
            )?;
            if let Some((_, _, rad)) = spatial
                && eval.closest_km > rad
            {
                return None;
            }
            if let Some([min_lon, min_lat, max_lon, max_lat]) = bbox {
                let any_in_box = v.fixes.iter().any(|f| {
                    let lh = (run_secs + i64::from(f.step_h) * 3600 - server_secs) as f64 / 3600.0;
                    lh >= -6.0
                        && lh <= horizon_hours as f64
                        && f.lon >= min_lon
                        && f.lon <= max_lon
                        && f.lat >= min_lat
                        && f.lat <= max_lat
                });
                if !any_in_box {
                    return None;
                }
            }
            Some(eval)
        })
        .collect();

    matched.sort_by(|a, b| {
        b.class_rank
            .cmp(&a.class_rank)
            .then_with(|| a.closest_km.total_cmp(&b.closest_km))
    });
    let total_matched = matched.len();
    let vortices_out: Vec<Value> = matched.into_iter().take(limit).map(|m| m.summary).collect();

    let mut mz_out: Vec<(f64, Value)> = Vec::new();
    if include_mz {
        for mz in &syn.data.moisture_zones {
            let valid_secs = run_secs + i64::from(mz.step_h) * 3600;
            let lh = (valid_secs - server_secs) as f64 / 3600.0;
            if lh < -6.0 || lh > horizon_hours as f64 {
                continue;
            }
            let dist = haversine_km(ref_point.0, ref_point.1, mz.lat, mz.lon);
            if let Some((_, _, rad)) = spatial
                && dist > rad
            {
                continue;
            }
            if let Some([min_lon, min_lat, max_lon, max_lat]) = bbox
                && (mz.lon < min_lon || mz.lon > max_lon || mz.lat < min_lat || mz.lat > max_lat)
            {
                continue;
            }
            let ivt = mz.ivt_kg_m_s.unwrap_or(0.0);
            let mfc = mz.mfc_mm_day.unwrap_or(0.0);
            if ivt < 400.0 && mfc < 30.0 {
                continue;
            }
            mz_out.push((
                ivt,
                json!({
                    "lat": round2(mz.lat),
                    "lon": round2(mz.lon),
                    "valid_utc": format_utc_rfc3339(valid_secs),
                    "lead_h": round1(lh),
                    "ivt_kg_m_s": round1(ivt),
                    "ivt_dir_deg": mz.ivt_dir_deg.map(f64::round),
                    "mfc_mm_day": round1(mfc),
                    "distance_km": round1(dist),
                }),
            ));
        }
        mz_out.sort_by(|a, b| b.0.total_cmp(&a.0));
        mz_out.truncate(10);
    }
    let moisture_zones_out: Vec<Value> = mz_out.into_iter().map(|(_, v)| v).collect();

    Ok(json!({
        "run_utc": syn.data.run_utc,
        "agencies_updated_utc": syn.data.agencies_updated_utc,
        "total_matched": total_matched,
        "vortices": vortices_out,
        "moisture_zones": moisture_zones_out,
        "meta": meta.build(),
    }))
}

fn sample_radar_frame_bilinear(
    frame: &DecodedWeatherFrame,
    bounds: [f64; 4],
    max_mm: f64,
    lat: f64,
    lon: f64,
) -> Option<f64> {
    let [bw, bs, be, bn] = bounds;
    if lon < bw || lon > be || lat < bs || lat > bn || be <= bw || bn <= bs {
        return None;
    }
    if frame.width < 2 || frame.height < 2 {
        return None;
    }
    let cf = (((lon - bw) / (be - bw)) * frame.width as f64 - 0.5)
        .clamp(0.0, (frame.width - 1) as f64);
    let rf = (((bn - lat) / (bn - bs)) * frame.height as f64 - 0.5)
        .clamp(0.0, (frame.height - 1) as f64);
    let c0 = cf.floor() as usize;
    let c1 = (c0 + 1).min(frame.width - 1);
    let r0 = rf.floor() as usize;
    let r1 = (r0 + 1).min(frame.height - 1);
    let tx = cf - c0 as f64;
    let ty = rf - r0 as f64;
    let ch = frame.channels;
    let read = |r: usize, c: usize| -> f64 {
        f64::from(*frame.rgba.get((r * frame.width + c) * ch).unwrap_or(&0))
    };
    let b = read(r0, c0) * (1.0 - tx) * (1.0 - ty)
        + read(r0, c1) * tx * (1.0 - ty)
        + read(r1, c0) * (1.0 - tx) * ty
        + read(r1, c1) * tx * ty;
    let b_u8 = b.round().clamp(0.0, 255.0) as u8;
    // Canonical sqrt_u8 decoder when interpolated value is exact integer; preserve bilinear float otherwise.
    if (b - f64::from(b_u8)).abs() < 1e-9 {
        Some(arus_hydraulics::decode_rain_u8(b_u8, max_mm))
    } else {
        let f = b / 255.0;
        Some(f * f * max_mm)
    }
}

#[allow(clippy::too_many_arguments)]
fn sample_upstream_catchment_rain(
    state: &ApiState,
    graph: &arus_hydraulics::BasinFlowGraph,
    samples: &[[f64; 3]],
    upstream_reach_ids: &[&str],
    measured_area_km2: Option<f64>,
    catchment_area_km2: Option<f64>,
    server_secs: i64,
    meta: &mut MetaBuilder,
) -> Option<Value> {
    if samples.is_empty() && upstream_reach_ids.is_empty() {
        return None;
    }
    let mut degraded_reason: Option<String> = None;
    let csr_loaded = state
        .context_dir
        .as_deref()
        .and_then(|d| state.catchment_rain_csr_cache.load(d))
        .and_then(|csr| match csr.data.validate_against_graph(graph) {
            Ok(()) => Some(csr),
            Err(err) => {
                degraded_reason = Some(err);
                None
            }
        });

    let mut past_3h_mean: Option<f64> = None;
    let mut past_3h_max: Option<f64> = None;
    let mut next_3h_mean: Option<f64> = None;
    let mut next_3h_max: Option<f64> = None;
    let mut source_name: Option<&'static str> = None;
    let mut aggregation_method: &'static str = "reach_point_fallback";
    let mut ownership_method: String = "unknown".to_owned();
    let mut terrain_resolution_m: Option<u32> = None;
    let mut terrain_area_fraction: f64 = 0.0;
    let mut legacy_area_fraction: f64 = 0.0;
    let mut outside_weather_domain_area_fraction: f64 = 0.0;
    let mut missing_weather_area_fraction: f64 = 0.0;
    let mut weather_grid: Option<String> = None;
    let mut mapped_reach_fraction: f64 = 0.0;
    let mut mapped_area_fraction: Option<f64> = None;
    let mut weather_valid_area_fraction: Option<f64> = None;
    let mut fallback_used: bool = true;

    if let Some(rdir) = resolve_weather_regional_dir(state)
        && let Some(rmeta_loaded) = load_json_file::<Value>(&rdir, "meta.json")
        && let Some(bounds_arr) = rmeta_loaded.data.get("bounds").and_then(|v| v.as_array())
        && bounds_arr.len() == 4
        && let (Some(bw), Some(bs), Some(be), Some(bn)) = (
            bounds_arr[0].as_f64(),
            bounds_arr[1].as_f64(),
            bounds_arr[2].as_f64(),
            bounds_arr[3].as_f64(),
        )
    {
        let bounds = [bw, bs, be, bn];
        let max_mm = rmeta_loaded
            .data
            .get("max_mm_hr")
            .and_then(|v| v.as_f64())
            .unwrap_or(60.0);
        let issued = rmeta_loaded
            .data
            .get("issued_utc")
            .and_then(value_as_nonempty_str);
        meta.record_source(
            "radar-2km",
            issued.as_deref(),
            rmeta_loaded.mtime_utc.as_deref(),
            rmeta_loaded.mtime_epoch_s,
            STALE_OBS_CADENCE_MIN,
            STALE_OBS_MIN,
        );
        let radar_age_min = issued
            .as_deref()
            .and_then(parse_utc_rfc3339_secs)
            .or(rmeta_loaded.mtime_epoch_s)
            .map(|s| ((server_secs - s) / 60).max(0));
        let radar_fresh = radar_age_min.is_some_and(|a| a <= STALE_OBS_MIN);

        if radar_fresh {
            let steps: Vec<i64> = rmeta_loaded
                .data
                .get("steps_min")
                .or_else(|| rmeta_loaded.data.get("steps"))
                .and_then(|v| v.as_array())
                .map(|a| a.iter().filter_map(|x| x.as_i64()).collect())
                .unwrap_or_default();

            let past_steps: Vec<i64> = steps
                .iter()
                .copied()
                .filter(|&sm| (-180..0).contains(&sm) && sm % 60 == 0)
                .collect();
            let next_steps: Vec<i64> = steps
                .iter()
                .copied()
                .filter(|&sm| (60..=180).contains(&sm) && sm % 60 == 0)
                .collect();

            let eval_window = |win_steps: &[i64]| -> Option<(f64, f64, Option<arus_hydraulics::CsrRainEvaluation>, Option<String>)> {
                    if win_steps.is_empty() {
                        return None;
                    }
                    let frames: Vec<Arc<DecodedWeatherFrame>> = win_steps
                        .iter()
                        .filter_map(|sm| {
                            decode_png_cached(
                                &state.weather_cache,
                                &rdir.join(format!("step_{sm}.png")),
                            )
                        })
                        .collect();
                    if frames.is_empty() {
                        return None;
                    }
                    let hr_scale = 3.0 / frames.len() as f64;
                    let fr0 = &frames[0];
                    // Prefer exact area-weighted sparse CSR operator when grid matches.
                    if let Some(ref csr_f) = csr_loaded
                        && !upstream_reach_ids.is_empty()
                        && let Some(op) = csr_f.data.grids.values().find(|op| {
                            op.matches_grid(fr0.width, fr0.height, bounds, "north_to_south")
                        })
                    {
                        let n_cells = op.cols * op.rows;
                        let mut acc = vec![0.0_f64; n_cells];
                        let mut hits = vec![0usize; n_cells];
                        for fr in &frames {
                            if fr.width != op.cols || fr.height != op.rows {
                                continue;
                            }
                            let ch = fr.channels;
                            for cidx in 0..n_cells {
                                let base = cidx * ch;
                                let b = *fr.rgba.get(base).unwrap_or(&0);
                                acc[cidx] += arus_hydraulics::decode_rain_u8(b, max_mm) * hr_scale;
                                hits[cidx] += 1;
                            }
                        }
                        let vals: Vec<Option<f64>> = acc
                            .into_iter()
                            .zip(hits)
                            .map(|(s, h)| {
                                if h > 0 {
                                    Some(s * (frames.len() as f64 / h as f64))
                                } else {
                                    None
                                }
                            })
                            .collect();
                        let eval = op.evaluate_upstream_rain(upstream_reach_ids, &vals);
                        if let (Some(m), Some(mx)) = (eval.mean_mm, eval.max_mm)
                            && eval.mapped_reaches > 0
                        {
                            let gid = Some(op.grid_id.clone());
                            return Some((round1(m), round1(mx), Some(eval), gid));
                        }
                    }
                    // Fallback: reach-point bilinear sampling.
                    let mut weighted_sum = 0.0_f64;
                    let mut weight_total = 0.0_f64;
                    let mut max_pt = 0.0_f64;
                    for &[lat, lon, w] in samples {
                        let mut pt_sum = 0.0_f64;
                        let mut hit = 0usize;
                        for fr in &frames {
                            if let Some(mm_hr) =
                                sample_radar_frame_bilinear(fr, bounds, max_mm, lat, lon)
                            {
                                pt_sum += mm_hr * hr_scale;
                                hit += 1;
                            }
                        }
                        if hit > 0 {
                            let pt_total = pt_sum * (frames.len() as f64 / hit as f64);
                            weighted_sum += pt_total * w;
                            weight_total += w;
                            max_pt = max_pt.max(pt_total);
                        }
                    }
                    if weight_total > 0.0 {
                        Some((round1(weighted_sum / weight_total), round1(max_pt), None, None))
                    } else {
                        None
                    }
                };

            if let Some((m, mx, eval_opt, gid)) = eval_window(&past_steps) {
                past_3h_mean = Some(m);
                past_3h_max = Some(mx);
                source_name = Some("radar-2km");
                if let Some(eval) = eval_opt {
                    aggregation_method = "csr_area_weighted_v1";
                    ownership_method = eval.ownership_method;
                    terrain_resolution_m = eval.terrain_resolution_m;
                    terrain_area_fraction = eval.terrain_area_fraction;
                    legacy_area_fraction = eval.legacy_area_fraction;
                    outside_weather_domain_area_fraction =
                        eval.outside_weather_domain_area_fraction;
                    missing_weather_area_fraction = eval.missing_weather_area_fraction;
                    weather_grid = gid;
                    mapped_reach_fraction = eval.mapped_reach_fraction;
                    mapped_area_fraction = measured_area_km2
                        .filter(|a| a.is_finite() && *a > 0.0)
                        .map(|a| (eval.mapped_area_m2 / 1.0e6 / a).clamp(0.0, 1.0));
                    weather_valid_area_fraction = eval.weather_valid_area_fraction;
                    fallback_used = false;
                }
            }
            if let Some((m, mx, eval_opt, gid)) = eval_window(&next_steps) {
                next_3h_mean = Some(m);
                next_3h_max = Some(mx);
                source_name = Some("radar-2km");
                if let Some(eval) = eval_opt {
                    aggregation_method = "csr_area_weighted_v1";
                    ownership_method = eval.ownership_method;
                    terrain_resolution_m = eval.terrain_resolution_m;
                    terrain_area_fraction = eval.terrain_area_fraction;
                    legacy_area_fraction = eval.legacy_area_fraction;
                    outside_weather_domain_area_fraction =
                        eval.outside_weather_domain_area_fraction;
                    missing_weather_area_fraction = eval.missing_weather_area_fraction;
                    weather_grid = gid;
                    mapped_reach_fraction = eval.mapped_reach_fraction;
                    mapped_area_fraction = measured_area_km2
                        .filter(|a| a.is_finite() && *a > 0.0)
                        .map(|a| (eval.mapped_area_m2 / 1.0e6 / a).clamp(0.0, 1.0));
                    weather_valid_area_fraction = eval.weather_valid_area_fraction;
                    fallback_used = false;
                }
            }
        }
    }

    // Fallback to global-nwp for next_3h if radar unavailable or out of radar bounds
    if next_3h_mean.is_none()
        && let Some(wdir) = resolve_weather_global_dir(state)
        && let Some(meta_loaded) = load_json_file::<GlobalMeta>(&wdir, "meta.json")
    {
        let gm = &meta_loaded.data;
        let run_secs = parse_utc_rfc3339_secs(&gm.run_utc)
            .or(meta_loaded.mtime_epoch_s)
            .unwrap_or(server_secs);
        let freshness_utc = gm
            .updated_utc
            .as_deref()
            .or(gm.nowcast_issued_utc.as_deref())
            .or(meta_loaded.mtime_utc.as_deref())
            .unwrap_or(gm.run_utc.as_str());
        meta.record_source(
            "weather-global",
            Some(freshness_utc),
            meta_loaded.mtime_utc.as_deref(),
            meta_loaded.mtime_epoch_s,
            STALE_NWP_CADENCE_MIN,
            STALE_NWP_MIN,
        );
        let next_step = gm.steps_h.iter().copied().min_by(|a, b| {
            let la = ((run_secs + i64::from(*a) * 3600 - server_secs) as f64 / 3600.0 - 3.0).abs();
            let lb = ((run_secs + i64::from(*b) * 3600 - server_secs) as f64 / 3600.0 - 3.0).abs();
            la.total_cmp(&lb)
        });
        if let Some(sh) = next_step
            && let Some(p) = find_step_file(&wdir, "step", sh)
            && let Some(fr) = decode_png_cached(&state.weather_cache, &p)
        {
            let mut handled_csr = false;
            if let Some(ref csr_f) = csr_loaded
                && !upstream_reach_ids.is_empty()
                && let Some(op) = csr_f.data.grids.values().find(|op| {
                    op.cols == fr.width && op.rows == fr.height && op.row_order == "north_to_south"
                })
            {
                let n_cells = op.cols * op.rows;
                let ch = fr.channels;
                let vals: Vec<Option<f64>> = (0..n_cells)
                    .map(|cidx| {
                        let b = f64::from(*fr.rgba.get(cidx * ch + 2).unwrap_or(&0));
                        let f = b / 255.0;
                        Some(f * f * f64::from(gm.tp3h_max_mm))
                    })
                    .collect();
                let eval = op.evaluate_upstream_rain(upstream_reach_ids, &vals);
                if let (Some(m), Some(mx)) = (eval.mean_mm, eval.max_mm)
                    && eval.mapped_reaches > 0
                {
                    next_3h_mean = Some(round1(m));
                    next_3h_max = Some(round1(mx));
                    source_name = Some("weather-global");
                    if fallback_used {
                        aggregation_method = "csr_area_weighted_v1";
                        ownership_method = eval.ownership_method;
                        terrain_resolution_m = eval.terrain_resolution_m;
                        terrain_area_fraction = eval.terrain_area_fraction;
                        legacy_area_fraction = eval.legacy_area_fraction;
                        outside_weather_domain_area_fraction =
                            eval.outside_weather_domain_area_fraction;
                        missing_weather_area_fraction = eval.missing_weather_area_fraction;
                        weather_grid = Some(op.grid_id.clone());
                        mapped_reach_fraction = eval.mapped_reach_fraction;
                        mapped_area_fraction = measured_area_km2
                            .filter(|a| a.is_finite() && *a > 0.0)
                            .map(|a| (eval.mapped_area_m2 / 1.0e6 / a).clamp(0.0, 1.0));
                        weather_valid_area_fraction = eval.weather_valid_area_fraction;
                        fallback_used = false;
                    }
                    handled_csr = true;
                }
            }
            if !handled_csr {
                let mut w_sum = 0.0_f64;
                let mut w_tot = 0.0_f64;
                let mut max_pt = 0.0_f64;
                for &[lat, lon, w] in samples {
                    if let Some(b_val) = bilinear_global_channel(&fr, lat, lon, 2) {
                        let f = b_val / 255.0;
                        let tp3h = f * f * f64::from(gm.tp3h_max_mm);
                        w_sum += tp3h * w;
                        w_tot += w;
                        max_pt = max_pt.max(tp3h);
                    }
                }
                if w_tot > 0.0 {
                    next_3h_mean = Some(round1(w_sum / w_tot));
                    next_3h_max = Some(round1(max_pt));
                    source_name = Some("weather-global");
                }
            }
        }
    }

    let src = source_name?;
    Some(json!({
        "source": src,
        "aggregation_method": aggregation_method,
        "rainfall_method": aggregation_method,
        "ownership_method": ownership_method,
        "terrain_resolution_m": terrain_resolution_m,
        "terrain_area_fraction": round3(terrain_area_fraction),
        "legacy_area_fraction": round3(legacy_area_fraction),
        "outside_weather_domain_area_fraction": round3(outside_weather_domain_area_fraction),
        "missing_weather_area_fraction": round3(missing_weather_area_fraction),
        "weather_grid": weather_grid,
        "fallback_used": fallback_used,
        "degraded_reason": degraded_reason,
        "graph_revision": graph.graph_revision,
        "terrain_revision": graph.terrain_revision,
        "mapped_reach_fraction": round3(mapped_reach_fraction),
        "mapped_area_fraction": mapped_area_fraction.map(round3),
        "weather_valid_area_fraction": weather_valid_area_fraction.map(round3),
        "catchment_area_km2": catchment_area_km2.map(round1),
        "past_3h_mean_mm": past_3h_mean,
        "past_3h_max_mm": past_3h_max,
        "next_3h_mean_mm": next_3h_mean,
        "next_3h_max_mm": next_3h_max,
    }))
}

/// Normalizes waterway names by stripping generic prefixes so Atlas and flow-graph names match.
fn normalize_river_name_key(name: &str) -> String {
    let lower = name.trim().to_ascii_lowercase();
    let cleaned: String = lower
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c.is_ascii_whitespace() {
                c
            } else {
                ' '
            }
        })
        .collect();
    let mut tokens: Vec<&str> = cleaned.split_whitespace().collect();
    while let Some(&first) = tokens.first() {
        if matches!(first, "sungai" | "sg" | "batang" | "btg" | "river" | "kuala") {
            tokens.remove(0);
        } else {
            break;
        }
    }
    while let Some(&last) = tokens.last() {
        if matches!(last, "river" | "sungai" | "sg") {
            tokens.pop();
        } else {
            break;
        }
    }
    tokens.join(" ")
}

/// Finds the canonical `BasinFlowGraph` reach matching an Atlas river name or reach ID,
/// preferring exact chainage interval binary search for segmented `atlas:<id>#<seg>` reaches.
#[allow(clippy::too_many_arguments)]
fn resolve_canonical_bfg_trace(
    bfg_idx: &arus_hydraulics::BasinFlowIndex,
    lat: f64,
    lon: f64,
    atlas_reach_id: Option<&str>,
    atlas_river_name: &str,
    atlas_chainage_m: Option<f64>,
    atlas_distance_m: Option<f64>,
    max_nodes: usize,
) -> Option<(arus_hydraulics::DownstreamTraceResult, f64)> {
    let graph = bfg_idx.graph();

    let mut best: Option<(u32, f64, f64, usize)> = None; // (order, area_km2, -dist_km, reach_idx)
    let mut best_dist_km = f64::INFINITY;
    let mut best_reach_idx: Option<usize> = None;

    // Direct O(1) lookup for v2/v3 `atlas:<reach_id>` entries (including `#seg` sub-reaches).
    if let Some(aid) = atlas_reach_id {
        let key = format!("atlas:{aid}");
        if let Some(ch_m) = atlas_chainage_m
            && let Some(ridx) = bfg_idx.reach_index_by_atlas_chainage(key.as_str(), ch_m)
        {
            best_reach_idx = Some(ridx);
            best_dist_km = atlas_distance_m.map(|d| d / 1000.0).unwrap_or(0.0);
        } else {
            let segs = bfg_idx.reach_indices_by_atlas_parent(key.as_str());
            if segs.len() == 1 {
                best_reach_idx = Some(segs[0]);
                best_dist_km = atlas_distance_m.map(|d| d / 1000.0).unwrap_or(0.0);
            } else if segs.len() > 1 {
                let mut nearest_idx = segs[0];
                let mut nearest_d = f64::INFINITY;
                for &ridx in segs {
                    let r = &graph.reaches[ridx];
                    let mut min_d = f64::INFINITY;
                    for &[rlat, rlon, _] in &r.rain_sample_points {
                        min_d = min_d.min(haversine_km(lat, lon, rlat, rlon));
                    }
                    for &[rlat, rlon, _] in &r.rain_cell_weights {
                        min_d = min_d.min(haversine_km(lat, lon, rlat, rlon));
                    }
                    if let (Some(clat), Some(clon)) = (r.confluence_lat, r.confluence_lon) {
                        min_d = min_d.min(haversine_km(lat, lon, clat, clon));
                    }
                    for g in &r.gauges {
                        min_d = min_d.min(haversine_km(lat, lon, g.lat, g.lon));
                    }
                    if min_d < nearest_d {
                        nearest_d = min_d;
                        nearest_idx = ridx;
                    }
                }
                best_reach_idx = Some(nearest_idx);
                best_dist_km = atlas_distance_m
                    .map(|d| d / 1000.0)
                    .unwrap_or(if nearest_d.is_finite() { nearest_d } else { 0.0 });
            } else if let Some(ridx) = bfg_idx.reach_index_by_id(key.as_str()) {
                best_reach_idx = Some(ridx);
                best_dist_km = atlas_distance_m.map(|d| d / 1000.0).unwrap_or(0.0);
            }
        }
    }

    let target_key = normalize_river_name_key(atlas_river_name);
    if best_reach_idx.is_none() && target_key.is_empty() {
        return None;
    }
    let ti = (lat / graph.tile_deg).floor() as i64;
    let tj = (lon / graph.tile_deg).floor() as i64;

    if best_reach_idx.is_none() {
        for di in -1..=1 {
        for dj in -1..=1 {
            let key = format!("{}:{}", ti + di, tj + dj);
            let Some(entries) = graph.tile_index.get(&key) else {
                continue;
            };
            for e in entries {
                let d_km = haversine_km(lat, lon, e.rep_lat, e.rep_lon);
                if d_km > 5.0 {
                    continue;
                }
                for cand_id in [Some(e.reach_id.as_str()), e.alt_reach_id.as_deref()]
                    .into_iter()
                    .flatten()
                {
                    let Some(ridx) = bfg_idx.reach_index_by_id(cand_id) else {
                        continue;
                    };
                    let reach = &graph.reaches[ridx];
                    if normalize_river_name_key(&reach.name) != target_key {
                        continue;
                    }
                    let cand = (reach.strahler_order, reach.upstream_area_km2, -d_km, ridx);
                    let is_better = match best {
                        None => true,
                        Some((bo, ba, bnd, _)) => {
                            cand.0 > bo
                                || (cand.0 == bo && cand.1 > ba + 1e-6)
                                || (cand.0 == bo && (cand.1 - ba).abs() <= 1e-6 && cand.2 > bnd)
                        }
                    };
                    if is_better {
                        best = Some(cand);
                        best_dist_km = d_km;
                        best_reach_idx = Some(ridx);
                    }
                }
            }
        }
    }
    }

    // Fallback scan over named reaches using rain_sample_points / confluence / gauges within 5 km
    // (covers reaches omitted from tile_index primary entries).
    if best_reach_idx.is_none() {
        for (ridx, reach) in graph.reaches.iter().enumerate() {
            if normalize_river_name_key(&reach.name) != target_key {
                continue;
            }
            let mut min_d = f64::INFINITY;
            for &[rlat, rlon, _] in &reach.rain_sample_points {
                min_d = min_d.min(haversine_km(lat, lon, rlat, rlon));
            }
            if let (Some(clat), Some(clon)) = (reach.confluence_lat, reach.confluence_lon) {
                min_d = min_d.min(haversine_km(lat, lon, clat, clon));
            }
            for g in &reach.gauges {
                min_d = min_d.min(haversine_km(lat, lon, g.lat, g.lon));
            }
            if min_d <= 5.0 {
                let cand = (reach.strahler_order, reach.upstream_area_km2, -min_d, ridx);
                let is_better = match best {
                    None => true,
                    Some((bo, ba, bnd, _)) => {
                        cand.0 > bo
                            || (cand.0 == bo && cand.1 > ba + 1e-6)
                            || (cand.0 == bo && (cand.1 - ba).abs() <= 1e-6 && cand.2 > bnd)
                    }
                };
                if is_better {
                    best = Some(cand);
                    best_dist_km = min_d;
                    best_reach_idx = Some(ridx);
                }
            }
        }
    }

    let start_idx = best_reach_idx?;
    let start_reach = &graph.reaches[start_idx];
    let mut chain = Vec::new();
    let mut visited = std::collections::HashSet::new();
    let mut cur_idx = Some(start_idx);
    let mut cum_km = 0.0_f64;
    let mut order = 0usize;
    let mut constraints = Vec::new();

    while let Some(idx) = cur_idx {
        if order >= max_nodes || !visited.insert(idx) {
            break;
        }
        let r = &graph.reaches[idx];
        if r.regulated_by_dam {
            constraints.push(format!("regulated_by_dam:{}", r.reach_id));
        }
        if r.tidal_backwater_zone {
            constraints.push(format!("tidal_backwater_zone:{}", r.reach_id));
        }
        chain.push(arus_hydraulics::DownstreamChainNode {
            order,
            reach_id: r.reach_id.clone(),
            river_name: r.name.clone(),
            cumulative_dem_d8_km: cum_km,
            mean_slope: r.mean_slope,
            regulated_by_dam: r.regulated_by_dam,
            tidal_backwater_zone: r.tidal_backwater_zone,
            terminal_kind: r.terminal_kind,
            confluence_label: r.confluence_label.clone(),
            gauges: r.gauges.clone(),
            hydraulic_travel_window_h: r.travel_window_h.clone(),
        });
        cum_km += r.dem_d8_distance_km.max(0.0);
        order += 1;
        cur_idx = r
            .downstream_reach_id
            .as_deref()
            .and_then(|id| bfg_idx.reach_index_by_id(id));
    }

    let bname = bfg_idx
        .basin_name_str(start_reach.basin_id.as_str())
        .to_owned();
    let rain_agg = bfg_idx.upstream_rain_aggregation(start_idx);

    Some((
        arus_hydraulics::DownstreamTraceResult {
            snap: arus_hydraulics::BasinSnapResult {
                basin_id: start_reach.basin_id.clone(),
                basin_name: bname,
                subbasin_id: start_reach.subbasin_id.clone(),
                reach_id: start_reach.reach_id.clone(),
                reach_name: start_reach.name.clone(),
                terminal_kind: start_reach.terminal_kind,
                catchment_area_source: start_reach.catchment_area_source.clone(),
                snap_distance_km: best_dist_km,
                divide_distance_km: None,
                near_divide: false,
                alternative_basin_id: None,
                alternative_basin_name: None,
                alternative_reach_id: None,
                alternative_reach_name: None,
            },
            upstream_area_km2: start_reach.upstream_area_km2,
            upstream_rain_samples: rain_agg.points,
            downstream_chain: chain,
            constraints,
        },
        rain_agg.valid_area_coverage_frac,
    ))
}

fn tool_trace_downstream(state: &ApiState, args: Value) -> Result<Value, String> {
    let has_lat_lon = args.get("lat").is_some() || args.get("lon").is_some();
    let station_id = args.get("station_id").and_then(value_as_nonempty_str);
    if has_lat_lon && station_id.is_some() {
        return Err("provide either (lat, lon) or station_id, not both".to_owned());
    }
    if !has_lat_lon && station_id.is_none() {
        return Err("provide either (lat, lon) or station_id".to_owned());
    }
    let lat_lon = if has_lat_lon {
        let lat = args
            .get("lat")
            .and_then(|v| v.as_f64())
            .ok_or_else(|| "missing numeric lat".to_owned())?;
        let lon = args
            .get("lon")
            .and_then(|v| v.as_f64())
            .ok_or_else(|| "missing numeric lon".to_owned())?;
        validate_lat_lon(lat, lon)?;
        Some((lat, lon))
    } else {
        None
    };
    let include_upstream_rain = args
        .get("include_upstream_rain")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    let max_nodes = args
        .get("max_nodes")
        .and_then(|v| v.as_u64())
        .and_then(|v| usize::try_from(v).ok())
        .unwrap_or(25)
        .clamp(1, 40);

    let server_secs = now_epoch_secs();
    let mut meta = MetaBuilder::new(server_secs);
    meta.add_caveat(CAVEAT_TRACE_TOPOLOGY_ONLY);

    let dir = state.context_dir.as_deref();
    let Some(bfg_loaded) = dir.and_then(|d| state.basin_flow_cache.load(d)) else {
        meta.record_missing("basin-flow-graph");
        return Ok(json!({
            "status": "no_basin_graph_coverage",
            "coverage": false,
            "forecast_status": "topology_and_observed_only",
            "live_gauges_status": "unavailable",
            "downstream_chain": [],
            "meta": meta.build(),
        }));
    };

    let graph = bfg_loaded.data.graph();
    let atlas_identity = match (lat_lon, dir) {
        (Some((lat, lon)), Some(d)) => crate::query_atlas_hydro_at(d, lat, lon),
        _ => None,
    };
    let mut crosswalk_status = "bfg_fallback";
    let mut snap_source = "basin_flow_graph";
    let mut valid_area_coverage_frac: Option<f64> = None;
    let atlas_chainage_m = atlas_identity
        .as_ref()
        .and_then(|aid| aid.get("chainage_m"))
        .and_then(|v| v.as_f64());
    let atlas_distance_m = atlas_identity
        .as_ref()
        .and_then(|aid| aid.get("distance_m"))
        .and_then(|v| v.as_f64());
    let atlas_bank_side = atlas_identity
        .as_ref()
        .and_then(|aid| aid.get("bank_side"))
        .and_then(|v| v.as_str())
        .map(str::to_owned);
    let trace_opt = if let Some((lat, lon)) = lat_lon {
        let mut canonical_hit = None;
        if let Some(ref aid) = atlas_identity
            && aid.get("found").and_then(|v| v.as_bool()).unwrap_or(false)
        {
            let rname = aid
                .get("river_name")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let rid_owned = aid.get("reach_id").and_then(|v| match v {
                Value::String(s) if !s.trim().is_empty() => Some(s.trim().to_owned()),
                Value::Number(n) => Some(n.to_string()),
                _ => None,
            });
            if !rname.trim().is_empty() || rid_owned.is_some() {
                if let Some((tr, cov_frac)) = resolve_canonical_bfg_trace(
                    &bfg_loaded.data,
                    lat,
                    lon,
                    rid_owned.as_deref(),
                    rname,
                    atlas_chainage_m,
                    atlas_distance_m,
                    max_nodes,
                ) {
                    let in_corr = aid
                        .get("in_corridor")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false);
                    crosswalk_status = if in_corr {
                        "canonical_corridor_match"
                    } else {
                        "atlas_name_match"
                    };
                    snap_source = "atlas_corridor";
                    valid_area_coverage_frac = Some(cov_frac);
                    canonical_hit = Some(tr);
                }
            }
        }
        canonical_hit.or_else(|| bfg_loaded.data.trace_from_lat_lon(lat, lon, max_nodes))
    } else if let Some(ref sid) = station_id {
        bfg_loaded.data.trace_from_station_id(sid, max_nodes)
    } else {
        None
    };

    let Some(trace) = trace_opt else {
        let mut meta_val = meta.build();
        if let Value::Object(ref mut m) = meta_val {
            m.insert("dem_source".to_owned(), json!(graph.dem_source));
            m.insert("dem_resolution_m".to_owned(), json!(graph.dem_resolution_m));
        }
        let (miss_status, cov) = if station_id.is_some() {
            ("station_not_found", true)
        } else {
            ("no_basin_graph_coverage", false)
        };
        return Ok(json!({
            "status": miss_status,
            "coverage": cov,
            "forecast_status": "topology_and_observed_only",
            "live_gauges_status": if dir.and_then(load_waterlevels_live).is_some() { "ok" } else { "unavailable" },
            "downstream_chain": [],
            "meta": meta_val,
        }));
    };

    // Load live river gauges (honoring ARUS_HIDE_LIVE_RV1)
    let rivers_loaded = dir.and_then(load_waterlevels_live);
    let live_gauges_status = if let Some(ref rf) = rivers_loaded {
        meta.record_source(
            "waterlevels-live",
            rf.data.fetched_utc.as_deref(),
            rf.mtime_utc.as_deref(),
            rf.mtime_epoch_s,
            STALE_OBS_CADENCE_MIN,
            STALE_OBS_MIN,
        );
        "ok"
    } else {
        meta.record_missing("waterlevels-live");
        "unavailable"
    };

    let station_by_id: HashMap<&str, &NormalizedRiverStation> = rivers_loaded
        .as_ref()
        .map(|rf| {
            rf.data
                .stations
                .iter()
                .filter_map(|s| s.station_id.as_deref().map(|id| (id, s)))
                .collect()
        })
        .unwrap_or_default();

    let find_live_station = |sid: &str, name: &str, glat: f64, glon: f64| -> Option<&NormalizedRiverStation> {
        if let Some(&hit) = station_by_id.get(sid) {
            return Some(hit);
        }
        let rf = rivers_loaded.as_ref()?;
        let name_lc = name.to_ascii_lowercase();
        rf.data.stations.iter().find(|s| {
            s.name.to_ascii_lowercase() == name_lc
                && haversine_km(glat, glon, s.lat, s.lon) <= 0.5
        })
    };

    let start_idx_opt = bfg_loaded.data.reach_index_by_id(&trace.snap.reach_id);
    let upstream_reach_ids: Vec<&str> = start_idx_opt
        .map(|i| bfg_loaded.data.upstream_reach_ids(i))
        .unwrap_or_default();
    let measured_area_opt = start_idx_opt.map(|i| {
        bfg_loaded.data.upstream_rain_aggregation(i).measured_area_km2
    });
    let area_is_unknown =
        trace.snap.catchment_area_source.as_deref() == Some("unknown");
    let reported_area_km2 = if area_is_unknown {
        None
    } else {
        Some(trace.upstream_area_km2)
    };
    let upstream_rain = if include_upstream_rain {
        sample_upstream_catchment_rain(
            state,
            graph,
            &trace.upstream_rain_samples,
            &upstream_reach_ids,
            measured_area_opt,
            reported_area_km2,
            server_secs,
            &mut meta,
        )
    } else {
        None
    };

    let snap_confidence = if trace.snap.snap_distance_km < 1.0 {
        "high"
    } else if trace.snap.snap_distance_km < 3.0 {
        "medium"
    } else {
        "low"
    };
    let alt_basin = match (
        &trace.snap.alternative_basin_id,
        &trace.snap.alternative_basin_name,
        &trace.snap.alternative_reach_id,
        &trace.snap.alternative_reach_name,
    ) {
        (Some(bid), bname, rid, rname) => Some(json!({
            "basin_id": bid,
            "basin_name": bname.as_deref().unwrap_or(bid.as_str()),
            "reach_id": rid,
            "reach_name": rname,
        })),
        _ => None,
    };
    // Max-nodes-invariant terminal_kind and terminal_confidence from precomputed reverse-topo index.
    let terminal_kind = start_idx_opt
        .and_then(|i| bfg_loaded.data.terminal_kind_for_reach(i))
        .or_else(|| trace.downstream_chain.last().and_then(|n| n.terminal_kind))
        .or(trace.snap.terminal_kind);
    let terminal_confidence = start_idx_opt
        .and_then(|i| bfg_loaded.data.terminal_confidence_for_reach(i))
        .map(str::to_owned);
    let graph_terminal = start_idx_opt.and_then(|i| bfg_loaded.data.graph_terminal_for_reach(i));
    let drainage_destination =
        start_idx_opt.and_then(|i| bfg_loaded.data.drainage_destination_for_reach(i));
    let hydraulic_boundary =
        start_idx_opt.and_then(|i| bfg_loaded.data.hydraulic_boundary_for_reach(i));
    let terminal_evidence = start_idx_opt
        .and_then(|i| bfg_loaded.data.terminal_evidence_for_reach(i))
        .map(str::to_owned);
    let start_reach_opt = start_idx_opt.map(|i| &graph.reaches[i]);
    let ownership_status = start_reach_opt.and_then(|r| r.ownership_status);
    let ownership_method = start_reach_opt.and_then(|r| r.ownership_method.as_deref());
    let mut missing_dem_upstream = 0usize;
    let mut owned_upstream = 0usize;
    let mut total_dem_area = 0.0_f64;
    let mut total_up_area = 0.0_f64;
    for &rid in &upstream_reach_ids {
        if let Some(ri) = bfg_loaded.data.reach_index_by_id(rid) {
            let rr = &graph.reaches[ri];
            let area = rr.local_area_km2.max(0.0);
            total_up_area += area;
            if rr.ownership_status == Some(arus_hydraulics::TerrainCoverage::MissingDem) {
                missing_dem_upstream += 1;
            } else {
                total_dem_area += area;
            }
            // NoOwnedCells and MissingDem MUST NOT count as owned terrain.
            let is_phys_owned = matches!(
                rr.ownership_status,
                Some(arus_hydraulics::TerrainCoverage::Complete)
                    | Some(arus_hydraulics::TerrainCoverage::Partial)
            ) && rr.ownership_method.as_deref() == Some("fabdem_d8")
                && rr.local_area_km2 > 0.0;
            if is_phys_owned {
                owned_upstream += 1;
            }
        }
    }
    let up_total = upstream_reach_ids.len().max(1) as f64;
    let dem_coverage_fraction = (upstream_reach_ids.len() - missing_dem_upstream) as f64 / up_total;
    let dem_area_coverage_fraction = if total_up_area > 0.0 {
        total_dem_area / total_up_area
    } else {
        dem_coverage_fraction
    };
    let ownership_coverage_fraction = owned_upstream as f64 / up_total;
    let physical_ownership_coverage_fraction = ownership_coverage_fraction;
    let reach_coverage_fraction = if !upstream_reach_ids.is_empty() {
        let valid_reaches = upstream_reach_ids
            .iter()
            .filter(|&&rid| bfg_loaded.data.reach_index_by_id(rid).is_some())
            .count();
        valid_reaches as f64 / upstream_reach_ids.len() as f64
    } else {
        0.0
    };
    let graph_coverage_fraction = reach_coverage_fraction;
    let csr_coverage_fraction = upstream_rain
        .as_ref()
        .and_then(|u| u.get("mapped_reach_fraction"))
        .and_then(|v| v.as_f64());
    let chainage_within_reach_m = match (atlas_chainage_m, start_reach_opt) {
        (Some(s), Some(r)) => r.chainage_start_m.map(|cs| (s - cs).max(0.0)),
        _ => None,
    };
    let s0_m = chainage_within_reach_m.unwrap_or(0.0);
    // Max-nodes-invariant distances from precomputed reverse-topological BasinFlowIndex vectors.
    let distance_to_segment_end_km = start_idx_opt
        .map(|i| round3((bfg_loaded.data.reach_length_m(i) - s0_m).max(0.0) / 1000.0));
    let distance_to_next_junction_km = start_idx_opt
        .and_then(|i| bfg_loaded.data.dist_to_next_junction_from_start_m(i))
        .map(|d| round3((d - s0_m).max(0.0) / 1000.0));
    let distance_to_terminal_km = start_idx_opt
        .map(|i| round3((bfg_loaded.data.dist_to_terminal_from_start_m(i) - s0_m).max(0.0) / 1000.0))
        .unwrap_or(0.0);
    let distance_to_ocean_km = start_idx_opt
        .and_then(|i| bfg_loaded.data.dist_to_ocean_from_start_m(i))
        .map(|d| round3((d - s0_m).max(0.0) / 1000.0));
    let distance_to_outlet_km = distance_to_terminal_km;

    let mut snap_obj = Map::new();
    snap_obj.insert("basin_id".to_owned(), json!(trace.snap.basin_id));
    snap_obj.insert("basin_name".to_owned(), json!(trace.snap.basin_name));
    snap_obj.insert("subbasin_id".to_owned(), json!(trace.snap.subbasin_id));
    snap_obj.insert("reach_id".to_owned(), json!(trace.snap.reach_id));
    snap_obj.insert("reach_name".to_owned(), json!(trace.snap.reach_name));
    snap_obj.insert("terminal_kind".to_owned(), json!(terminal_kind));
    snap_obj.insert("terminal_confidence".to_owned(), json!(terminal_confidence));
    snap_obj.insert("graph_terminal".to_owned(), json!(graph_terminal));
    snap_obj.insert(
        "drainage_destination".to_owned(),
        json!(drainage_destination),
    );
    snap_obj.insert("hydraulic_boundary".to_owned(), json!(hydraulic_boundary));
    snap_obj.insert("terminal_evidence".to_owned(), json!(terminal_evidence));
    snap_obj.insert("ownership_status".to_owned(), json!(ownership_status));
    snap_obj.insert("ownership_method".to_owned(), json!(ownership_method));
    snap_obj.insert("graph_revision".to_owned(), json!(graph.graph_revision));
    snap_obj.insert("terrain_revision".to_owned(), json!(graph.terrain_revision));
    snap_obj.insert(
        "dem_coverage_fraction".to_owned(),
        json!(round3(dem_coverage_fraction)),
    );
    snap_obj.insert(
        "dem_area_coverage_fraction".to_owned(),
        json!(round3(dem_area_coverage_fraction)),
    );
    snap_obj.insert(
        "ownership_coverage_fraction".to_owned(),
        json!(round3(ownership_coverage_fraction)),
    );
    snap_obj.insert(
        "physical_ownership_coverage_fraction".to_owned(),
        json!(round3(physical_ownership_coverage_fraction)),
    );
    snap_obj.insert(
        "reach_coverage_fraction".to_owned(),
        json!(round3(reach_coverage_fraction)),
    );
    snap_obj.insert(
        "graph_coverage_fraction".to_owned(),
        json!(round3(graph_coverage_fraction)),
    );
    snap_obj.insert(
        "csr_coverage_fraction".to_owned(),
        json!(csr_coverage_fraction.map(round3)),
    );
    snap_obj.insert(
        "catchment_area_source".to_owned(),
        json!(trace.snap.catchment_area_source),
    );
    snap_obj.insert(
        "catchment_area_km2".to_owned(),
        json!(reported_area_km2.map(round1)),
    );
    snap_obj.insert(
        "snap_distance_km".to_owned(),
        json!(round3(trace.snap.snap_distance_km)),
    );
    snap_obj.insert(
        "chainage_m".to_owned(),
        json!(atlas_chainage_m.map(round2)),
    );
    snap_obj.insert(
        "chainage_within_reach_m".to_owned(),
        json!(chainage_within_reach_m.map(round2)),
    );
    snap_obj.insert("bank_side".to_owned(), json!(atlas_bank_side));
    snap_obj.insert(
        "distance_to_segment_end_km".to_owned(),
        json!(distance_to_segment_end_km),
    );
    snap_obj.insert(
        "distance_to_next_junction_km".to_owned(),
        json!(distance_to_next_junction_km),
    );
    snap_obj.insert(
        "distance_to_terminal_km".to_owned(),
        json!(distance_to_terminal_km),
    );
    snap_obj.insert(
        "distance_to_ocean_km".to_owned(),
        json!(distance_to_ocean_km),
    );
    snap_obj.insert(
        "distance_to_outlet_km".to_owned(),
        json!(distance_to_outlet_km),
    );
    snap_obj.insert(
        "mapped_reach_fraction".to_owned(),
        json!(valid_area_coverage_frac.map(round3)),
    );
    snap_obj.insert("snap_confidence".to_owned(), json!(snap_confidence));
    snap_obj.insert(
        "divide_distance_km".to_owned(),
        json!(trace.snap.divide_distance_km.map(round2)),
    );
    snap_obj.insert("near_divide".to_owned(), json!(trace.snap.near_divide));
    if let Some(ab) = alt_basin {
        snap_obj.insert("alternative_basin".to_owned(), ab);
    }

    let chain_out: Vec<Value> = trace
        .downstream_chain
        .iter()
        .map(|node| {
            let gauges_out: Vec<Value> = node
                .gauges
                .iter()
                .map(|g| {
                    let cum_g_km = round2(node.cumulative_dem_d8_km + g.dist_from_reach_head_km);
                    let mut gobj = Map::new();
                    gobj.insert("station_id".to_owned(), json!(g.station_id));
                    gobj.insert("name".to_owned(), json!(g.name));
                    gobj.insert("cumulative_dem_d8_km".to_owned(), json!(cum_g_km));
                    gobj.insert("match_quality".to_owned(), json!(g.match_quality));
                    if let Some(live) = find_live_station(&g.station_id, &g.name, g.lat, g.lon) {
                        gobj.insert("status".to_owned(), json!(live.status));
                        gobj.insert("level_m".to_owned(), json!(round2(live.level_m)));
                        gobj.insert(
                            "headroom_to_alert_m".to_owned(),
                            json!(live.alert_m.map(|a| round2(a - live.level_m))),
                        );
                        gobj.insert(
                            "headroom_to_danger_m".to_owned(),
                            json!(live.danger_m.map(|d| round2(d - live.level_m))),
                        );
                        gobj.insert("delta_1h_m".to_owned(), json!(live.delta_1h_m));
                        gobj.insert("delta_3h_m".to_owned(), json!(live.delta_3h_m));
                        gobj.insert("trend".to_owned(), json!(live.trend));
                        gobj.insert("updated_utc".to_owned(), json!(live.updated_utc));
                    }
                    Value::Object(gobj)
                })
                .collect();

            json!({
                "order": node.order,
                "reach_id": node.reach_id,
                "river_name": node.river_name,
                "cumulative_dem_d8_km": round2(node.cumulative_dem_d8_km),
                "mean_slope": node.mean_slope,
                "regulated_by_dam": node.regulated_by_dam,
                "tidal_backwater_zone": node.tidal_backwater_zone,
                "terminal_kind": node.terminal_kind,
                "confluence_label": node.confluence_label,
                "gauges": gauges_out,
                "hydraulic_travel_window_h": node.hydraulic_travel_window_h,
            })
        })
        .collect();

    let mut meta_val = meta.build();
    if let Value::Object(ref mut m) = meta_val {
        m.insert("dem_source".to_owned(), json!(graph.dem_source));
        m.insert("dem_resolution_m".to_owned(), json!(graph.dem_resolution_m));
    }

    Ok(json!({
        "status": "ok",
        "coverage": true,
        "forecast_status": "topology_and_observed_only",
        "live_gauges_status": live_gauges_status,
        "crosswalk_status": crosswalk_status,
        "snap_source": snap_source,
        "atlas_identity": atlas_identity,
        "snap": Value::Object(snap_obj),
        "upstream_rain": upstream_rain,
        "downstream_chain": chain_out,
        "constraints": trace.constraints,
        "meta": meta_val,
    }))
}

fn resolve_feedback_db_path(state: &ApiState) -> Result<PathBuf, String> {
    if let Ok(env_path) = std::env::var("ARUS_MCP_FEEDBACK_DB") {
        let trimmed = env_path.trim();
        if !trimmed.is_empty() {
            return Ok(PathBuf::from(trimmed));
        }
    }
    let dir = state
        .context_dir
        .as_deref()
        .ok_or_else(|| "feedback storage unavailable: context_dir not configured".to_owned())?;
    if let Some(parent) = dir.parent() {
        let data_dir = parent.join("data");
        if data_dir.is_dir() {
            return Ok(data_dir.join("mcp-feedback.sqlite"));
        }
    }
    Ok(dir.join("mcp-feedback.sqlite"))
}

fn open_feedback_db(path: &Path) -> Result<Connection, String> {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let conn = Connection::open(path)
        .map_err(|e| format!("failed to open feedback db {}: {e}", path.display()))?;
    conn.execute_batch(
        "PRAGMA journal_mode = WAL;
         PRAGMA busy_timeout = 5000;
         PRAGMA foreign_keys = ON;
         CREATE TABLE IF NOT EXISTS feedback_items (
             id INTEGER PRIMARY KEY AUTOINCREMENT,
             created_utc TEXT NOT NULL,
             updated_utc TEXT NOT NULL,
             category TEXT NOT NULL,
             title TEXT NOT NULL,
             message TEXT NOT NULL,
             location_label TEXT,
             lat REAL,
             lon REAL,
             tool_context TEXT,
             client_name TEXT,
             status TEXT NOT NULL DEFAULT 'open',
             upvotes INTEGER NOT NULL DEFAULT 1,
             ip_hash TEXT NOT NULL
         );
         CREATE TABLE IF NOT EXISTS feedback_votes (
             request_id INTEGER NOT NULL,
             ip_hash TEXT NOT NULL,
             created_utc TEXT NOT NULL,
             PRIMARY KEY (request_id, ip_hash),
             FOREIGN KEY (request_id) REFERENCES feedback_items(id) ON DELETE CASCADE
         );
         CREATE INDEX IF NOT EXISTS idx_feedback_status_upvotes
             ON feedback_items(status, upvotes DESC, updated_utc DESC);",
    )
    .map_err(|e| format!("failed to initialize feedback schema: {e}"))?;
    Ok(conn)
}

fn hash_client_ip(ip: IpAddr) -> String {
    let salt = std::env::var("ARUS_MCP_FEEDBACK_SALT")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "arus-mcp-feedback-v1".to_owned());
    let mut hasher = Sha256::new();
    hasher.update(salt.as_bytes());
    hasher.update(b":");
    hasher.update(ip.to_string().as_bytes());
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(32);
    for b in &digest[..16] {
        hex.push_str(&format!("{b:02x}"));
    }
    hex
}

fn valid_feedback_category(cat: &str) -> bool {
    matches!(
        cat,
        "feature_request" | "bug_report" | "data_accuracy" | "coverage_request" | "general"
    )
}

fn tool_list_feedback(state: &ApiState, args: Value) -> Result<Value, String> {
    let category = args
        .get("category")
        .and_then(value_as_nonempty_str)
        .map(|s| s.to_ascii_lowercase());
    if let Some(ref c) = category
        && !valid_feedback_category(c)
    {
        return Err(format!("invalid category '{c}'"));
    }
    let status = args
        .get("status")
        .and_then(|v| v.as_str())
        .unwrap_or("open")
        .to_ascii_lowercase();
    if !matches!(status.as_str(), "open" | "planned" | "shipped" | "all") {
        return Err("status must be 'open', 'planned', 'shipped', or 'all'".to_owned());
    }
    let query = args.get("query").and_then(value_as_nonempty_str);
    if let Some(ref q) = query
        && q.chars().count() > 100
    {
        return Err("query must be <= 100 characters".to_owned());
    }
    let limit = args
        .get("limit")
        .and_then(|v| v.as_u64())
        .unwrap_or(20)
        .clamp(1, 50) as i64;

    let db_path = resolve_feedback_db_path(state)?;
    let conn = open_feedback_db(&db_path)?;

    let status_param = if status == "all" { "" } else { status.as_str() };
    let cat_param = category.as_deref().unwrap_or("");
    let like_param = query
        .as_deref()
        .map(|q| format!("%{}%", q.to_ascii_lowercase()))
        .unwrap_or_default();

    let mut stmt = conn
        .prepare(
            "SELECT id, category, title, message, location_label, lat, lon, status, upvotes, created_utc, updated_utc
             FROM feedback_items
             WHERE (?1 = '' OR status = ?1)
               AND (?2 = '' OR category = ?2)
               AND (?3 = '' OR lower(title) LIKE ?3 OR lower(message) LIKE ?3 OR lower(COALESCE(location_label, '')) LIKE ?3)
             ORDER BY upvotes DESC, updated_utc DESC
             LIMIT ?4",
        )
        .map_err(|e| format!("failed to prepare feedback query: {e}"))?;

    let rows = stmt
        .query_map(params![status_param, cat_param, like_param, limit], |row| {
            let id: i64 = row.get(0)?;
            let cat: String = row.get(1)?;
            let title: String = row.get(2)?;
            let message: String = row.get(3)?;
            let loc_label: Option<String> = row.get(4)?;
            let lat: Option<f64> = row.get(5)?;
            let lon: Option<f64> = row.get(6)?;
            let st: String = row.get(7)?;
            let upvotes: i64 = row.get(8)?;
            let created_utc: String = row.get(9)?;
            let updated_utc: String = row.get(10)?;
            Ok(json!({
                "id": id,
                "category": cat,
                "title": title,
                "message": message,
                "location_label": loc_label,
                "lat": lat,
                "lon": lon,
                "status": st,
                "upvotes": upvotes,
                "created_utc": created_utc,
                "updated_utc": updated_utc,
            }))
        })
        .map_err(|e| format!("failed to query feedback: {e}"))?;

    let mut items = Vec::new();
    for r in rows {
        if let Ok(v) = r {
            items.push(v);
        }
    }

    let server_secs = now_epoch_secs();
    let meta = MetaBuilder::new(server_secs);
    Ok(json!({
        "total_returned": items.len(),
        "items": items,
        "meta": meta.build(),
    }))
}

fn tool_submit_feedback(
    state: &ApiState,
    args: Value,
    client_ip: IpAddr,
) -> Result<Value, String> {
    let server_secs = now_epoch_secs();
    let now_utc =
        format_utc_rfc3339(server_secs).unwrap_or_else(|| "1970-01-01T00:00:00Z".to_owned());
    let ip_hash = hash_client_ip(client_ip);
    let db_path = resolve_feedback_db_path(state)?;
    let mut conn = open_feedback_db(&db_path)?;

    if let Some(upvote_id) = args.get("upvote_id").and_then(|v| v.as_i64()) {
        if upvote_id <= 0 {
            return Err("upvote_id must be a positive integer".to_owned());
        }
        state.mcp_limiter.check_feedback_quota(client_ip, true)?;

        let tx = conn
            .transaction()
            .map_err(|e| format!("failed to start upvote transaction: {e}"))?;
        let existing: Option<(String, String, i64)> = tx
            .query_row(
                "SELECT title, status, upvotes FROM feedback_items WHERE id = ?1",
                params![upvote_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()
            .map_err(|e| format!("failed to lookup feedback item {upvote_id}: {e}"))?;
        let Some((title, status, current_upvotes)) = existing else {
            return Err(format!(
                "feedback item {upvote_id} not found; call list_feedback to view valid IDs"
            ));
        };

        let inserted = tx
            .execute(
                "INSERT OR IGNORE INTO feedback_votes (request_id, ip_hash, created_utc) VALUES (?1, ?2, ?3)",
                params![upvote_id, ip_hash, now_utc],
            )
            .map_err(|e| format!("failed to record upvote: {e}"))?;

        let (action, final_upvotes) = if inserted > 0 {
            tx.execute(
                "UPDATE feedback_items SET upvotes = upvotes + 1, updated_utc = ?2 WHERE id = ?1",
                params![upvote_id, now_utc],
            )
            .map_err(|e| format!("failed to increment upvotes: {e}"))?;
            ("upvoted", current_upvotes + 1)
        } else {
            ("already_upvoted", current_upvotes)
        };
        tx.commit()
            .map_err(|e| format!("failed to commit upvote: {e}"))?;

        let meta = MetaBuilder::new(server_secs);
        return Ok(json!({
            "action": action,
            "id": upvote_id,
            "title": title,
            "status": status,
            "upvotes": final_upvotes,
            "meta": meta.build(),
        }));
    }

    // Create new collective request
    let category = args
        .get("category")
        .and_then(value_as_nonempty_str)
        .map(|s| s.to_ascii_lowercase())
        .ok_or_else(|| {
            "missing category (or pass upvote_id to upvote an existing request)".to_owned()
        })?;
    if !valid_feedback_category(&category) {
        return Err(format!("invalid category '{category}'"));
    }
    let title = args
        .get("title")
        .and_then(value_as_nonempty_str)
        .ok_or_else(|| "missing title (5..120 chars)".to_owned())?;
    let title_len = title.chars().count();
    if !(5..=120).contains(&title_len) {
        return Err("title must be 5..=120 characters".to_owned());
    }
    let message = args
        .get("message")
        .and_then(value_as_nonempty_str)
        .ok_or_else(|| "missing message (5..1000 chars)".to_owned())?;
    let msg_len = message.chars().count();
    if !(5..=1000).contains(&msg_len) {
        return Err("message must be 5..=1000 characters".to_owned());
    }

    let (loc_label, lat, lon) = if let Some(loc) = args.get("location").and_then(|v| v.as_object()) {
        let lbl = loc.get("label").and_then(value_as_nonempty_str);
        if let Some(ref l) = lbl
            && l.chars().count() > 80
        {
            return Err("location.label must be <= 80 characters".to_owned());
        }
        let la = loc.get("lat").and_then(|v| v.as_f64());
        let lo = loc.get("lon").and_then(|v| v.as_f64());
        if let (Some(a), Some(b)) = (la, lo) {
            validate_lat_lon(a, b)?;
        }
        (lbl, la, lo)
    } else {
        (None, None, None)
    };

    let tool_context = args.get("tool_context").and_then(value_as_nonempty_str);
    if let Some(ref tc) = tool_context
        && tc.chars().count() > 120
    {
        return Err("tool_context must be <= 120 characters".to_owned());
    }
    let client_name = args.get("client_name").and_then(value_as_nonempty_str);
    if let Some(ref cn) = client_name
        && cn.chars().count() > 60
    {
        return Err("client_name must be <= 60 characters".to_owned());
    }

    state.mcp_limiter.check_feedback_quota(client_ip, false)?;

    let tx = conn
        .transaction()
        .map_err(|e| format!("failed to start create transaction: {e}"))?;
    tx.execute(
        "INSERT INTO feedback_items
            (created_utc, updated_utc, category, title, message, location_label, lat, lon, tool_context, client_name, status, upvotes, ip_hash)
         VALUES (?1, ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 'open', 1, ?10)",
        params![
            now_utc,
            category,
            title,
            message,
            loc_label,
            lat,
            lon,
            tool_context,
            client_name,
            ip_hash
        ],
    )
    .map_err(|e| format!("failed to insert feedback item: {e}"))?;
    let new_id = tx.last_insert_rowid();
    tx.execute(
        "INSERT OR IGNORE INTO feedback_votes (request_id, ip_hash, created_utc) VALUES (?1, ?2, ?3)",
        params![new_id, ip_hash, now_utc],
    )
    .map_err(|e| format!("failed to record initial vote: {e}"))?;
    tx.commit()
        .map_err(|e| format!("failed to commit feedback item: {e}"))?;

    let meta = MetaBuilder::new(server_secs);
    Ok(json!({
        "action": "created",
        "id": new_id,
        "category": category,
        "title": title,
        "status": "open",
        "upvotes": 1,
        "meta": meta.build(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::Request;
    use tower::ServiceExt;

    fn write_solid_png(
        path: &Path,
        width: u32,
        height: u32,
        color_type: png::ColorType,
        pixel: &[u8],
    ) -> Result<(), String> {
        let file = std::fs::File::create(path).map_err(|e| e.to_string())?;
        let mut encoder = png::Encoder::new(std::io::BufWriter::new(file), width, height);
        encoder.set_color(color_type);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().map_err(|e| e.to_string())?;
        let mut buf = Vec::with_capacity((width * height) as usize * pixel.len());
        for _ in 0..(width * height) {
            buf.extend_from_slice(pixel);
        }
        writer.write_image_data(&buf).map_err(|e| e.to_string())?;
        Ok(())
    }

    fn build_fixture_state() -> Result<(tempfile::TempDir, ApiState), String> {
        let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
        let ctx = dir.path().join("context");
        std::fs::create_dir_all(&ctx).map_err(|e| e.to_string())?;
        let now_s = now_epoch_secs();
        let now_iso = format_utc_rfc3339(now_s).ok_or_else(|| "fmt now".to_owned())?;
        let plus1h_ms = (now_s + 3600) * 1000;
        let plus8h_ms = (now_s + 8 * 3600) * 1000;

        // alerts-live.json
        let alerts = json!({
            "cycle_id": "20261204-2100",
            "issued_utc": now_iso,
            "frames": [
                {
                    "valid_ms": plus1h_ms,
                    "lead_min": 60,
                    "source": "radar-nowcast",
                    "alerts": [
                        {
                            "lat": 3.10,
                            "lon": 101.60,
                            "radius_km": 15.0,
                            "tier": "warning",
                            "trigger": "radar_rate",
                            "label": "Valley Basin",
                            "code": "VB01",
                            "peak_mm_hr": 55.0,
                            "peak_3h_mm": 70.0
                        }
                    ]
                },
                {
                    "valid_ms": plus8h_ms,
                    "lead_min": 480,
                    "source": "global-nwp",
                    "alerts": [
                        {
                            "lat": 3.10,
                            "lon": 101.60,
                            "radius_km": 15.0,
                            "tier": "watch",
                            "trigger": "nwp_qpf",
                            "label": "Valley Basin",
                            "code": "VB01",
                            "peak_mm_hr": 18.0,
                            "peak_24h_mm": 85.0
                        }
                    ]
                }
            ]
        });
        std::fs::write(
            ctx.join("alerts-live.json"),
            serde_json::to_vec(&alerts).map_err(|e| e.to_string())?,
        )
        .map_err(|e| e.to_string())?;

        // waterlevels-live.json (includes tide gauge + normal river + alert river at 15km)
        let rivers = json!({
            "fetched_utc": now_iso,
            "stations": [
                {
                    "name": "Coastal Tide",
                    "region": "Coast",
                    "lat": 3.10,
                    "lon": 101.60,
                    "kind": "tide",
                    "status": "danger",
                    "level_m": 4.2
                },
                {
                    "name": "Upper Gauge",
                    "region": "Valley Basin",
                    "district": "North",
                    "main_basin": "Main River",
                    "lat": 3.11,
                    "lon": 101.61,
                    "kind": "river",
                    "status": "normal",
                    "level_m": 12.1,
                    "alert_m": 13.0,
                    "warning_m": 14.0,
                    "danger_m": 15.0,
                    "trend": "rising",
                    "delta_1h_m": 0.25,
                    "updated_utc": now_iso
                },
                {
                    "name": "Midstream Gauge",
                    "region": "Valley Basin",
                    "lat": 3.23,
                    "lon": 101.60,
                    "kind": "river",
                    "status": "alert",
                    "level_m": 18.4,
                    "alert_m": 18.0,
                    "warning_m": 19.5,
                    "danger_m": 21.0
                }
            ]
        });
        std::fs::write(
            ctx.join("waterlevels-live.json"),
            serde_json::to_vec(&rivers).map_err(|e| e.to_string())?,
        )
        .map_err(|e| e.to_string())?;

        // shelters-live.json (generic + legacy alias keys + unknown capacity)
        let shelters = json!({
            "fetched_utc": now_iso,
            "points": [
                {
                    "name": "Hall A",
                    "region": "Valley Basin",
                    "district": "North",
                    "lat": 3.12,
                    "lon": 101.62,
                    "occupants": 120,
                    "families": 32,
                    "capacity_pct": 60.0,
                    "hazard": "flood"
                },
                {
                    "nama": "Hall Full",
                    "negeri": "Valley Basin",
                    "daerah": "South",
                    "latti": 3.09,
                    "longi": 101.59,
                    "mangsa": 200,
                    "keluarga": 50,
                    "kapasiti": "",
                    "bencana": "flood"
                }
            ]
        });
        std::fs::write(
            ctx.join("shelters-live.json"),
            serde_json::to_vec(&shelters).map_err(|e| e.to_string())?,
        )
        .map_err(|e| e.to_string())?;

        // rain-obs-live.json
        let rain_obs = json!({
            "fetched_utc": now_iso,
            "points": [
                { "lat": 3.10, "lon": 101.60, "rain_1h_mm": 12.5, "rain_24h_mm": 85.0 }
            ]
        });
        std::fs::write(
            ctx.join("rain-obs-live.json"),
            serde_json::to_vec(&rain_obs).map_err(|e| e.to_string())?,
        )
        .map_err(|e| e.to_string())?;

        // live/demo_basin/grid.json + frames.bin
        let basin_dir = ctx.join("live").join("demo_basin");
        std::fs::create_dir_all(&basin_dir).map_err(|e| e.to_string())?;
        let grid = json!({
            "metadata": {
                "cols": 2,
                "rows": 2,
                "dx_m": 30.0,
                "wgs84_bounds": [101.55, 3.05, 101.65, 3.15]
            },
            "envelope": { "max_depth_m": [0.8, 0.8, 0.8, 0.8] }
        });
        std::fs::write(
            basin_dir.join("grid.json"),
            serde_json::to_vec(&grid).map_err(|e| e.to_string())?,
        )
        .map_err(|e| e.to_string())?;
        std::fs::write(basin_dir.join("frames.bin"), b"stub").map_err(|e| e.to_string())?;

        // radar-2km (0..+6h)
        let rdir = ctx.join("radar-2km");
        std::fs::create_dir_all(&rdir).map_err(|e| e.to_string())?;
        let rmeta = json!({
            "issued_utc": now_iso,
            "bounds": [101.0, 2.5, 102.5, 4.0],
            "max_mm_hr": 60.0,
            "steps_min": [0, 60, 120, 180, 240, 300, 360]
        });
        std::fs::write(
            rdir.join("meta.json"),
            serde_json::to_vec(&rmeta).map_err(|e| e.to_string())?,
        )
        .map_err(|e| e.to_string())?;
        for sm in [0, 60, 120, 180, 240, 300, 360] {
            write_solid_png(
                &rdir.join(format!("step_{sm}.png")),
                4,
                4,
                png::ColorType::Grayscale,
                &[128],
            )?;
        }

        // weather-global (3-hourly up to +48h)
        let wdir = ctx.join("weather-global");
        std::fs::create_dir_all(&wdir).map_err(|e| e.to_string())?;
        let steps_h: Vec<u32> = (0..=48).step_by(3).collect();
        let wmeta = json!({
            "run_utc": now_iso,
            "resolution_deg": 0.25,
            "u_range_ms": [-30.0, 30.0],
            "v_range_ms": [-30.0, 30.0],
            "tp3h_max_mm": 120.0,
            "steps_h": steps_h,
            "sources": ["global"]
        });
        std::fs::write(
            wdir.join("meta.json"),
            serde_json::to_vec(&wmeta).map_err(|e| e.to_string())?,
        )
        .map_err(|e| e.to_string())?;
        for &sh in &steps_h {
            // Light rain (~1.25 mm/hr -> ~30mm in 24h: tp3h = 3.75mm -> b = sqrt(3.75/120)*255 = 45)
            write_solid_png(
                &wdir.join(format!("step_{sh:03}.png")),
                4,
                4,
                png::ColorType::Rgba,
                &[150, 140, 45, 255],
            )?;
            // p90: step 9h has p90 ~6.5 mm/hr (b = sqrt(6.5/40)*255 = 103); others ~1 mm/hr (b = 40)
            let p90_b = if sh == 9 { 103 } else { 40 };
            write_solid_png(
                &wdir.join(format!("p90_{sh:03}.png")),
                4,
                4,
                png::ColorType::Grayscale,
                &[p90_b],
            )?;
            // thermo: high MUCAPE (~2000 -> r=161), high TCWV (~60 -> g=191), low CIN (~10 -> b=47)
            write_solid_png(
                &wdir.join(format!("thermo_{sh:03}.png")),
                4,
                4,
                png::ColorType::Rgb,
                &[161, 191, 47],
            )?;
        }

        let mut cfg = crate::config::ServerConfig::default();
        cfg.public_base_url = Some("https://arus.example.org".to_owned());
        let state = ApiState::open(dir.path())
            .map_err(|e| e.to_string())?
            .with_config(cfg)
            .with_context_dir(ctx);
        Ok((dir, state))
    }

    async fn post_mcp(
        app: &axum::Router,
        body: &Value,
        extra_headers: &[(&str, &str)],
    ) -> Result<(StatusCode, HeaderMap, Vec<u8>), String> {
        let mut req = Request::builder()
            .method("POST")
            .uri("/mcp")
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::ACCEPT, "application/json, text/event-stream");
        for &(k, v) in extra_headers {
            req = req.header(k, v);
        }
        let bytes = serde_json::to_vec(body).map_err(|e| e.to_string())?;
        let resp = app
            .clone()
            .oneshot(req.body(Body::from(bytes)).map_err(|e| e.to_string())?)
            .await
            .map_err(|e| e.to_string())?;
        let status = resp.status();
        let headers = resp.headers().clone();
        let out = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
            .await
            .map_err(|e| e.to_string())?
            .to_vec();
        Ok((status, headers, out))
    }

    #[tokio::test]
    async fn mcp_protocol_initialize_notifications_batch_and_structured_content() -> Result<(), String> {
        let (_dir, state) = build_fixture_state()?;
        let app = crate::router(state);

        // GET /mcp -> 405 Method Not Allowed
        let get_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/mcp")
                    .body(Body::empty())
                    .map_err(|e| e.to_string())?,
            )
            .await
            .map_err(|e| e.to_string())?;
        assert_eq!(get_resp.status(), StatusCode::METHOD_NOT_ALLOWED);

        // Initialize 2025-06-18 echoes MCP-Protocol-Version
        let (st, hdrs, raw) = post_mcp(
            &app,
            &json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": { "protocolVersion": "2025-06-18" }
            }),
            &[],
        )
        .await?;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(
            hdrs.get("mcp-protocol-version").and_then(|v| v.to_str().ok()),
            Some("2025-06-18")
        );
        let init_json: Value = serde_json::from_slice(&raw).map_err(|e| e.to_string())?;
        assert_eq!(init_json["result"]["protocolVersion"], "2025-06-18");

        // Notification without id -> 202 empty body
        let (st_n, _, raw_n) = post_mcp(
            &app,
            &json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
            &[],
        )
        .await?;
        assert_eq!(st_n, StatusCode::ACCEPTED);
        assert!(raw_n.is_empty());

        // tools/call with MCP-Protocol-Version: 2025-06-18 includes structuredContent
        let (_, _, raw_v6) = post_mcp(
            &app,
            &json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/call",
                "params": { "name": "get_system_status", "arguments": {} }
            }),
            &[("MCP-Protocol-Version", "2025-06-18")],
        )
        .await?;
        let v6: Value = serde_json::from_slice(&raw_v6).map_err(|e| e.to_string())?;
        assert!(v6["result"].get("structuredContent").is_some());

        // tools/call with 2025-03-26 omits structuredContent
        let (_, _, raw_v3) = post_mcp(
            &app,
            &json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/call",
                "params": { "name": "get_system_status", "arguments": {} }
            }),
            &[("MCP-Protocol-Version", "2025-03-26")],
        )
        .await?;
        let v3: Value = serde_json::from_slice(&raw_v3).map_err(|e| e.to_string())?;
        assert!(v3["result"].get("structuredContent").is_none());

        // Batch > 10 and empty batch [] return -32600; valid batch succeeds
        let big_batch = Value::Array(
            (0..11)
                .map(|i| json!({ "jsonrpc": "2.0", "id": i, "method": "ping" }))
                .collect(),
        );
        let (_, _, raw_b) = post_mcp(&app, &big_batch, &[]).await?;
        let bj: Value = serde_json::from_slice(&raw_b).map_err(|e| e.to_string())?;
        assert_eq!(bj["error"]["code"], -32600);

        let (_, _, raw_empty) = post_mcp(&app, &json!([]), &[]).await?;
        let ej: Value = serde_json::from_slice(&raw_empty).map_err(|e| e.to_string())?;
        assert_eq!(ej["error"]["code"], -32600);

        let (_, _, raw_ok_batch) = post_mcp(
            &app,
            &json!([
                { "jsonrpc": "2.0", "id": 10, "method": "ping" },
                { "jsonrpc": "2.0", "id": 11, "method": "resources/list" }
            ]),
            &[],
        )
        .await?;
        let ok_b: Value = serde_json::from_slice(&raw_ok_batch).map_err(|e| e.to_string())?;
        assert_eq!(ok_b.as_array().map(Vec::len), Some(2));

        // resources/read arus://about and unknown URI -> -32602
        let (_, _, raw_about) = post_mcp(
            &app,
            &json!({
                "jsonrpc": "2.0",
                "id": 12,
                "method": "resources/read",
                "params": { "uri": "arus://about" }
            }),
            &[],
        )
        .await?;
        let about_j: Value = serde_json::from_slice(&raw_about).map_err(|e| e.to_string())?;
        assert!(
            about_j["result"]["contents"][0]["text"]
                .as_str()
                .is_some_and(|t| t.contains("Hydrological Intelligence Platform"))
        );

        let (_, _, raw_bad_uri) = post_mcp(
            &app,
            &json!({
                "jsonrpc": "2.0",
                "id": 13,
                "method": "resources/read",
                "params": { "uri": "arus://nope" }
            }),
            &[],
        )
        .await?;
        let bad_uri_j: Value = serde_json::from_slice(&raw_bad_uri).map_err(|e| e.to_string())?;
        assert_eq!(bad_uri_j["error"]["code"], -32602);

        // Absent MCP-Protocol-Version header omits structuredContent; invalid coords return isError: true
        let (_, _, raw_no_ver) = post_mcp(
            &app,
            &json!({
                "jsonrpc": "2.0",
                "id": 14,
                "method": "tools/call",
                "params": { "name": "get_system_status", "arguments": {} }
            }),
            &[],
        )
        .await?;
        let no_ver_j: Value = serde_json::from_slice(&raw_no_ver).map_err(|e| e.to_string())?;
        assert!(no_ver_j["result"].get("structuredContent").is_none());

        let (_, _, raw_err) = post_mcp(
            &app,
            &json!({
                "jsonrpc": "2.0",
                "id": 15,
                "method": "tools/call",
                "params": { "name": "get_site_verdict", "arguments": { "lat": 999.0, "lon": 0.0 } }
            }),
            &[],
        )
        .await?;
        let err_j: Value = serde_json::from_slice(&raw_err).map_err(|e| e.to_string())?;
        assert_eq!(err_j["result"]["isError"], true);

        Ok(())
    }

    fn run_tool(state: &ApiState, name: &str, args: Value) -> Result<Value, String> {
        execute_tool(state, name, args, IpAddr::V4(Ipv4Addr::LOCALHOST))
    }

    #[tokio::test]
    async fn mcp_tools_calibration_coverage_and_safety() -> Result<(), String> {
        let (_dir, state) = build_fixture_state()?;

        // 1. get_system_status shows river_stage_forecast gated_unverified & ARUS brand metadata
        let status = run_tool(&state, "get_system_status", json!({}))?;
        assert_eq!(status["about"]["title"], "ARUS — Hydrological Intelligence Platform");
        assert_eq!(
            status["about"]["developer"]["name"],
            "Malaysia AI Technical Alliance (MATA)"
        );
        let subs = status["subsystems"]
            .as_array()
            .ok_or_else(|| "missing subsystems".to_owned())?;
        let rsf = subs
            .iter()
            .find(|s| s["id"] == "river_stage_forecast")
            .ok_or_else(|| "missing river_stage_forecast".to_owned())?;
        assert_eq!(rsf["status"], "gated_unverified");
        assert_eq!(rsf["usable_for_decisions"], false);

        // 2. Out-of-coverage site returns explicit coverage=false & no_active_basin_coverage
        let far = run_tool(&state, "get_site_verdict", json!({ "lat": 45.0, "lon": -75.0 }))?;
        assert_eq!(far["coverage"]["in_radar_domain"], false);
        assert_eq!(far["coverage"]["in_flood_basin"], false);
        assert_eq!(far["flood_depth"]["status"], "no_active_basin_coverage");

        // Calibration checks on far site:
        // - 3_12h has p90 ~6.5 mm/hr (>= 6.0) -> watch (capped at watch, never warning)
        // - 24_48h has ~30 mm rain + high convective_potential alone with p90 ~1 mm/hr ->
        //   Wait: 30 mm >= 15.0 + high convective_potential triggers convective watch!
        //   Check 3_12h is watch and 12_24h/24_48h are never escalated above watch.
        let windows = far["outlook_windows"]
            .as_array()
            .ok_or_else(|| "missing outlook_windows".to_owned())?;
        assert_eq!(windows.len(), 4);
        assert_eq!(windows[1]["window"], "3_12h");
        assert_eq!(windows[1]["risk_level"], "watch");
        assert!(windows[1]["p90_local_peak_mm_hr"].as_f64().unwrap_or(0.0) >= 25.0);
        for w in &windows[1..] {
            assert_ne!(w["risk_level"], "warning");
            assert_ne!(w["risk_level"], "danger");
        }

        // 3. In-coverage site gets antecedent_note + downstream lag caveat + lat/lon on nearby lists
        let near = run_tool(&state, "get_site_verdict", json!({ "lat": 3.10, "lon": 101.60 }))?;
        assert_eq!(near["coverage"]["in_radar_domain"], true);
        assert_eq!(near["coverage"]["in_flood_basin"], true);
        assert_eq!(near["flood_depth"]["status"], "modeled");
        assert!(near["risk_summary"].get("antecedent_note").is_some());
        let caveats = near["meta"]["caveats"]
            .as_array()
            .ok_or_else(|| "missing caveats".to_owned())?;
        assert!(
            caveats
                .iter()
                .any(|c| c.as_str().is_some_and(|s| s.contains("Upstream headwater rain")))
        );
        assert!(near["nearby_rivers"][0].get("lat").is_some());
        assert!(near["nearby_shelters"][0].get("lat").is_some());

        // 4. Multi-site locations[] mode
        let multi = run_tool(
            &state,
            "get_site_verdict",
            json!({
                "locations": [
                    { "label": "Valley", "lat": 3.10, "lon": 101.60 },
                    { "label": "Remote", "lat": 45.0, "lon": -75.0 }
                ]
            }),
        )?;
        assert_eq!(multi["sites"].as_array().map(Vec::len), Some(2));
        assert_eq!(multi["ranked_by_peak_risk"][0], "Valley");

        // 5. get_river_status excludes tide, defaults min_status=all on lat/lon, emits crest caveat
        let rv = run_tool(
            &state,
            "get_river_status",
            json!({ "lat": 3.10, "lon": 101.60, "radius_km": 25 }),
        )?;
        let stns = rv["stations"]
            .as_array()
            .ok_or_else(|| "missing stations".to_owned())?;
        assert_eq!(stns.len(), 2);
        assert!(stns.iter().all(|s| s["kind"] != "tide"));
        assert!(
            rv["meta"]["caveats"]
                .as_array()
                .is_some_and(|c| c.iter().any(|x| x.as_str() == Some(CAVEAT_GATED_CREST)))
        );

        // 6. list_relief_centers parses legacy alias, capacity_pct=null, and only_with_space
        let all_sh = run_tool(&state, "list_relief_centers", json!({}))?;
        assert_eq!(all_sh["total_open"], 2);
        let space_sh = run_tool(
            &state,
            "list_relief_centers",
            json!({ "only_with_space": true }),
        )?;
        assert_eq!(space_sh["total_open"], 1);
        assert_eq!(space_sh["shelters"][0]["name"], "Hall A");

        // 7. get_storm_outlook labels radar-nowcast vs radar-nwp-blend vs global-nwp & hides thermo by default
        let outlook = run_tool(
            &state,
            "get_storm_outlook",
            json!({ "lat": 3.10, "lon": 101.60, "horizon_hours": 18 }),
        )?;
        let steps = outlook["steps"]
            .as_array()
            .ok_or_else(|| "missing steps".to_owned())?;
        assert!(steps.iter().any(|s| s["source"] == "radar-nowcast"));
        assert!(steps.iter().any(|s| s["source"] == "radar-nwp-blend"));
        assert!(steps.iter().any(|s| s["source"] == "global-nwp"));
        assert!(steps.iter().all(|s| s.get("mucape_j_kg").is_none()));
        assert!(steps.iter().all(|s| s.get("wind_u_ms").is_none()));

        let outlook_thermo = run_tool(
            &state,
            "get_storm_outlook",
            json!({ "lat": 3.10, "lon": 101.60, "horizon_hours": 18, "include_thermo": true }),
        )?;
        assert!(
            outlook_thermo["steps"]
                .as_array()
                .is_some_and(|arr| arr.iter().any(|s| s.get("mucape_j_kg").is_some()))
        );

        // 8. list_active_alerts bbox filter
        let bbox_alerts = run_tool(
            &state,
            "list_active_alerts",
            json!({ "bbox": [101.0, 2.5, 102.0, 3.5], "horizon_hours": 12 }),
        )?;
        assert_eq!(bbox_alerts["total_matched"], 1);

        // 9. get_area_briefing with 48h horizon
        let brief = run_tool(
            &state,
            "get_area_briefing",
            json!({ "region": "Valley", "horizon_hours": 48 }),
        )?;
        assert_eq!(brief["summary_counts"]["active_alerts"], 1);
        assert_eq!(brief["outlook_windows"].as_array().map(Vec::len), Some(4));

        // 10. build_map_link encoding & validation
        let link = run_tool(
            &state,
            "build_map_link",
            json!({
                "lat": 3.10,
                "lon": 101.60,
                "layers": ["flood", "alerts", "rivers"],
                "annotations": [
                    { "type": "pin", "lat": 3.10, "lon": 101.60, "color": "red", "label": "Target" }
                ]
            }),
        )?;
        let url_str = link["url"].as_str().unwrap_or("");
        assert!(url_str.starts_with("https://arus.example.org/?tab=live&lat=3.10000&lon=101.60000"));
        assert!(url_str.contains("&layers=flood,alerts,rivers"));
        assert!(url_str.contains("&ann="));

        let bad_color = run_tool(
            &state,
            "build_map_link",
            json!({
                "lat": 3.10,
                "lon": 101.60,
                "annotations": [{ "type": "pin", "lat": 3.10, "lon": 101.60, "color": "neon" }]
            }),
        );
        assert!(bad_color.is_err());

        Ok(())
    }

    #[tokio::test]
    async fn mcp_security_origin_cors_body_limit_ip_and_rate_limit() -> Result<(), String> {
        let (_dir, mut state) = build_fixture_state()?;
        state.mcp_limiter = Arc::new(McpRateLimiter::new(60, 2.0));
        let app = crate::router(state);

        // Origin: null -> 403
        let (st_null, _, _) = post_mcp(
            &app,
            &json!({ "jsonrpc": "2.0", "id": 1, "method": "ping" }),
            &[("Origin", "null")],
        )
        .await?;
        assert_eq!(st_null, StatusCode::FORBIDDEN);

        // Origin: http://localhost.evil.com -> 403
        let (st_evil, _, _) = post_mcp(
            &app,
            &json!({ "jsonrpc": "2.0", "id": 1, "method": "ping" }),
            &[("Origin", "http://localhost.evil.com")],
        )
        .await?;
        assert_eq!(st_evil, StatusCode::FORBIDDEN);

        // OPTIONS preflight with allowed localhost origin -> 204 + ACAO
        let opt_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("OPTIONS")
                    .uri("/mcp")
                    .header("Origin", "http://localhost:3000")
                    .body(Body::empty())
                    .map_err(|e| e.to_string())?,
            )
            .await
            .map_err(|e| e.to_string())?;
        assert_eq!(opt_resp.status(), StatusCode::NO_CONTENT);
        assert_eq!(
            opt_resp
                .headers()
                .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
                .and_then(|v| v.to_str().ok()),
            Some("http://localhost:3000")
        );

        // > 64 KiB body -> 413
        let huge = vec![b' '; 70 * 1024];
        let huge_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/mcp")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(huge))
                    .map_err(|e| e.to_string())?,
            )
            .await
            .map_err(|e| e.to_string())?;
        assert_eq!(huge_resp.status(), StatusCode::PAYLOAD_TOO_LARGE);

        // Burst=2 rate limit -> 3rd request returns 429 + Retry-After
        let ping = json!({ "jsonrpc": "2.0", "id": 1, "method": "ping" });
        let (s1, _, _) = post_mcp(&app, &ping, &[]).await?;
        let (s2, _, _) = post_mcp(&app, &ping, &[]).await?;
        let (s3, h3, _) = post_mcp(&app, &ping, &[]).await?;
        assert_eq!(s1, StatusCode::OK);
        assert_eq!(s2, StatusCode::OK);
        assert_eq!(s3, StatusCode::TOO_MANY_REQUESTS);
        assert!(h3.get(header::RETRY_AFTER).is_some());

        // Untrusted peer ignores spoofed X-Forwarded-For; trusted loopback picks rightmost non-trusted IP
        let mut hdrs = HeaderMap::new();
        hdrs.insert(
            HeaderName::from_static("x-forwarded-for"),
            HeaderValue::from_static("9.9.9.9, 1.2.3.4"),
        );
        let untrusted_peer = SocketAddr::from(([203, 0, 113, 9], 43210));
        assert_eq!(
            extract_client_ip(&hdrs, Some(untrusted_peer)),
            IpAddr::V4(Ipv4Addr::new(203, 0, 113, 9))
        );
        let loopback_peer = SocketAddr::from(([127, 0, 0, 1], 43210));
        assert_eq!(
            extract_client_ip(&hdrs, Some(loopback_peer)),
            IpAddr::V4(Ipv4Addr::new(1, 2, 3, 4))
        );

        // Auth check: public when key is unset, 401 when set without header, 200 with Bearer or X-API-Key
        let empty_hdrs = HeaderMap::new();
        assert!(check_auth_with_key(&empty_hdrs, None).is_ok());
        assert_eq!(
            check_auth_with_key(&empty_hdrs, Some("secret-token")),
            Err(StatusCode::UNAUTHORIZED)
        );
        let mut bearer_hdrs = HeaderMap::new();
        bearer_hdrs.insert(
            header::AUTHORIZATION,
            HeaderValue::from_static("Bearer secret-token"),
        );
        assert!(check_auth_with_key(&bearer_hdrs, Some("secret-token")).is_ok());
        let mut key_hdrs = HeaderMap::new();
        key_hdrs.insert(
            HeaderName::from_static("x-api-key"),
            HeaderValue::from_static("secret-token"),
        );
        assert!(check_auth_with_key(&key_hdrs, Some("secret-token")).is_ok());

        Ok(())
    }

    #[test]
    fn convective_potential_alone_and_light_24h_rain_do_not_trigger_watch() -> Result<(), String> {
        // High convective potential with CIN=25 -> high; CIN=35 -> moderate
        assert_eq!(convective_band(1800.0, 58.0, 25.0), "high");
        assert_eq!(convective_band(1800.0, 58.0, 35.0), "moderate");
        // ARF downscaling: 6.0 mm/hr -> ~27.1 mm/hr local peak
        let local = p90_local_peak(6.0);
        assert!((26.0..=28.0).contains(&local));

        // End-to-end fixture: dry NWP (0 mm rain, p90=0) + high convection alone -> all windows "none"
        let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
        let ctx = dir.path().join("context");
        let wdir = ctx.join("weather-global");
        std::fs::create_dir_all(&wdir).map_err(|e| e.to_string())?;
        let now_s = now_epoch_secs();
        let now_iso = format_utc_rfc3339(now_s).ok_or_else(|| "fmt now".to_owned())?;
        let steps_h: Vec<u32> = (0..=48).step_by(3).collect();
        let wmeta = json!({
            "run_utc": now_iso,
            "resolution_deg": 0.25,
            "u_range_ms": [-30.0, 30.0],
            "v_range_ms": [-30.0, 30.0],
            "tp3h_max_mm": 120.0,
            "steps_h": steps_h,
            "sources": ["global"]
        });
        std::fs::write(
            wdir.join("meta.json"),
            serde_json::to_vec(&wmeta).map_err(|e| e.to_string())?,
        )
        .map_err(|e| e.to_string())?;
        for &sh in &steps_h {
            // 0..24h dry (b=0) with high thermo; 24..48h light rain (~30mm/24h, b=45) with low thermo
            let rain_b = if sh >= 24 { 45 } else { 0 };
            let thermo_px: [u8; 3] = if sh < 24 { [161, 191, 47] } else { [20, 50, 200] };
            write_solid_png(
                &wdir.join(format!("step_{sh:03}.png")),
                4,
                4,
                png::ColorType::Rgba,
                &[128, 128, rain_b, 255],
            )?;
            write_solid_png(
                &wdir.join(format!("p90_{sh:03}.png")),
                4,
                4,
                png::ColorType::Grayscale,
                &[0],
            )?;
            write_solid_png(
                &wdir.join(format!("thermo_{sh:03}.png")),
                4,
                4,
                png::ColorType::Rgb,
                &thermo_px,
            )?;
        }

        // Also test NOW alert with negative lead_min (-10 min) counts in 0_3h window
        let alerts = json!({
            "cycle_id": "now-test",
            "issued_utc": now_iso,
            "frames": [{
                "valid_ms": (now_s - 600) * 1000,
                "lead_min": -10,
                "source": "radar-nowcast",
                "alerts": [{
                    "lat": 5.0,
                    "lon": 100.0,
                    "radius_km": 15.0,
                    "tier": "warning",
                    "label": "Now Zone",
                    "code": "NZ01",
                    "peak_mm_hr": 55.0
                }]
            }]
        });
        std::fs::write(
            ctx.join("alerts-live.json"),
            serde_json::to_vec(&alerts).map_err(|e| e.to_string())?,
        )
        .map_err(|e| e.to_string())?;

        let state = ApiState::open(dir.path())
            .map_err(|e| e.to_string())?
            .with_context_dir(ctx);

        // Far from alert: 0_3h..12_24h have high convection alone -> none; 24_48h has ~30mm -> none
        let dry_v = run_tool(&state, "get_site_verdict", json!({ "lat": 20.0, "lon": 100.0 }))?;
        let wins = dry_v["outlook_windows"]
            .as_array()
            .ok_or_else(|| "missing windows".to_owned())?;
        assert_eq!(wins[0]["risk_level"], "none");
        assert_eq!(wins[1]["risk_level"], "none");
        assert_eq!(wins[2]["risk_level"], "none");
        assert_eq!(wins[3]["risk_level"], "none");

        // At NOW alert point (lead_min = -10): 0_3h picks it up and sets now_level = danger
        let now_v = run_tool(&state, "get_site_verdict", json!({ "lat": 5.0, "lon": 100.0 }))?;
        assert_eq!(now_v["outlook_windows"][0]["alert_count"], 1);
        assert_eq!(now_v["risk_summary"]["now_level"], "danger");
        Ok(())
    }

    #[test]
    fn mcp_feedback_create_list_upvote_and_dedupe() -> Result<(), String> {
        let (_dir, state) = build_fixture_state()?;
        let ip_a = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1));
        let ip_b = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 2));

        let created = execute_tool(
            &state,
            "submit_feedback",
            json!({
                "category": "coverage_request",
                "title": "Add river gauges for North Valley",
                "message": "Please add live river gauge coverage along the North Valley tributary.",
                "location": { "label": "North Valley", "lat": 3.25, "lon": 101.70 },
                "client_name": "gemini"
            }),
            ip_a,
        )?;
        assert_eq!(created["action"], "created");
        assert_eq!(created["upvotes"], 1);
        let id = created["id"]
            .as_i64()
            .ok_or_else(|| "missing feedback id".to_owned())?;

        // Same IP upvoting again is deduplicated
        let dup = execute_tool(&state, "submit_feedback", json!({ "upvote_id": id }), ip_a)?;
        assert_eq!(dup["action"], "already_upvoted");
        assert_eq!(dup["upvotes"], 1);

        // Second IP upvoting increments count to 2
        let up = execute_tool(&state, "submit_feedback", json!({ "upvote_id": id }), ip_b)?;
        assert_eq!(up["action"], "upvoted");
        assert_eq!(up["upvotes"], 2);

        // list_feedback finds it by keyword query and returns upvotes == 2
        let listed = execute_tool(
            &state,
            "list_feedback",
            json!({ "query": "North Valley", "category": "coverage_request" }),
            ip_b,
        )?;
        assert_eq!(listed["total_returned"], 1);
        assert_eq!(listed["items"][0]["upvotes"], 2);
        assert_eq!(listed["items"][0]["id"], id);
        Ok(())
    }

    #[test]
    fn mcp_freshness_spatial_dedupe_and_state_aliases() -> Result<(), String> {
        assert_eq!(classify_freshness(Some(10), 15, 30), "fresh");
        assert_eq!(classify_freshness(Some(25), 15, 30), "awaiting_next_cycle");
        assert_eq!(classify_freshness(Some(45), 15, 30), "delayed");
        assert_eq!(classify_freshness(None, 15, 30), "unavailable");

        let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
        let ctx = dir.path().join("context");
        std::fs::create_dir_all(&ctx).map_err(|e| e.to_string())?;
        let now_s = now_epoch_secs();
        let now_iso = format_utc_rfc3339(now_s).ok_or_else(|| "fmt now".to_owned())?;

        // capabilities.json with generic region_aliases
        std::fs::write(
            ctx.join("capabilities.json"),
            r#"{"region_aliases":{"NRG":"North Region"}}"#,
        )
        .map_err(|e| e.to_string())?;

        // waterlevels-live.json using state/basin/river/updated_myt schema
        let rivers = json!({
            "updated_utc": now_iso,
            "stations": [{
                "name": "North Bridge",
                "state": "NRG",
                "basin": "Alpha Basin",
                "river": "Alpha River",
                "lat": 6.10,
                "lon": 102.10,
                "level_m": 9.5,
                "alert_m": 8.0,
                "status": "Danger",
                "updated_myt": "05/12/2026 05:15"
            }]
        });
        std::fs::write(
            ctx.join("waterlevels-live.json"),
            serde_json::to_vec(&rivers).map_err(|e| e.to_string())?,
        )
        .map_err(|e| e.to_string())?;

        // Two alerts at different coordinates BOTH using per-frame code "W1"
        let alerts = json!({
            "cycle_id": "c1",
            "issued_utc": now_iso,
            "frames": [
                {
                    "valid_ms": now_s * 1000,
                    "source": "radar",
                    "alerts": [{ "lat": 6.12, "lon": 102.11, "radius_km": 20.0, "tier": "warning", "label": "North", "code": "W1", "peak_mm_hr": 55.0 }]
                },
                {
                    "valid_ms": (now_s + 1800) * 1000,
                    "source": "radar",
                    "alerts": [{ "lat": 2.40, "lon": 102.50, "radius_km": 20.0, "tier": "warning", "label": "South", "code": "W1", "peak_mm_hr": 52.0 }]
                }
            ]
        });
        std::fs::write(
            ctx.join("alerts-live.json"),
            serde_json::to_vec(&alerts).map_err(|e| e.to_string())?,
        )
        .map_err(|e| e.to_string())?;

        let state = ApiState::open(dir.path())
            .map_err(|e| e.to_string())?
            .with_context_dir(ctx);

        // Both W1 alerts survive spatial deduplication, and North alert gets nearest_reference
        let res_a = run_tool(&state, "list_active_alerts", json!({ "horizon_hours": 6 }))?;
        assert_eq!(res_a["total_matched"], 2);
        let north_alert = res_a["alerts"]
            .as_array()
            .and_then(|a| a.iter().find(|x| x["label"] == "North"))
            .ok_or_else(|| "missing North alert".to_owned())?;
        assert!(
            north_alert["nearest_reference"]
                .as_str()
                .is_some_and(|s| s.contains("North Bridge") && s.contains("North Region"))
        );

        // Region query "North Region" resolves via capabilities.json region_aliases ("NRG")
        let res_r = run_tool(
            &state,
            "get_river_status",
            json!({ "region": "North Region", "min_status": "alert" }),
        )?;
        assert_eq!(res_r["counts"]["danger"], 1);
        assert_eq!(res_r["stations"][0]["river"], "Alpha River");
        Ok(())
    }

    #[test]
    fn mcp_upstream_v4_2_schema_and_thermo_snap() -> Result<(), String> {
        let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
        let ctx = dir.path().join("context");
        let wdir = ctx.join("weather-global");
        std::fs::create_dir_all(&wdir).map_err(|e| e.to_string())?;
        let now_s = now_epoch_secs();
        let now_iso = format_utc_rfc3339(now_s).ok_or_else(|| "fmt now".to_owned())?;
        let run_old_iso = format_utc_rfc3339(now_s - 6 * 3600).ok_or_else(|| "fmt old".to_owned())?;
        let next_upd_iso = format_utc_rfc3339(now_s + 3600).ok_or_else(|| "fmt next".to_owned())?;
        let changed_iso = format_utc_rfc3339(now_s - 7200).ok_or_else(|| "fmt chg".to_owned())?;

        // 1. weather-global with hourly steps [6, 7, 8] and 3-hourly thermo_006.png only
        let wmeta = json!({
            "run_utc": run_old_iso,
            "updated_utc": now_iso,
            "next_expected_update_utc": next_upd_iso,
            "resolution_deg": 0.25,
            "u_range_ms": [-30.0, 30.0],
            "v_range_ms": [-30.0, 30.0],
            "tp3h_max_mm": 120.0,
            "steps_h": [6, 7, 8],
            "sources": ["global"]
        });
        std::fs::write(
            wdir.join("meta.json"),
            serde_json::to_vec(&wmeta).map_err(|e| e.to_string())?,
        )
        .map_err(|e| e.to_string())?;
        for sh in [6u32, 7, 8] {
            write_solid_png(
                &wdir.join(format!("step_{sh:03}.png")),
                4,
                4,
                png::ColorType::Rgba,
                &[140, 140, 60, 255],
            )?;
        }
        write_solid_png(
            &wdir.join("thermo_006.png"),
            4,
            4,
            png::ColorType::Rgb,
            &[161, 191, 47],
        )?;

        // 2. alerts-live.json with stable event_id across frames
        let alerts = json!({
            "cycle_id": "e1",
            "issued_utc": now_iso,
            "frames": [
                {
                    "valid_ms": now_s * 1000,
                    "source": "radar",
                    "alerts": [{
                        "event_id": "ff-N054E1031",
                        "lat": 5.40,
                        "lon": 103.10,
                        "radius_km": 15.0,
                        "tier": "watch",
                        "label": "East Coast",
                        "code": "A1",
                        "peak_mm_hr": 22.0
                    }]
                },
                {
                    "valid_ms": (now_s + 1800) * 1000,
                    "source": "radar",
                    "alerts": [{
                        "event_id": "ff-N054E1031",
                        "lat": 5.55,
                        "lon": 103.22,
                        "radius_km": 15.0,
                        "tier": "warning",
                        "label": "East Coast, Terengganu",
                        "code": "W1",
                        "peak_mm_hr": 52.0
                    }]
                }
            ]
        });
        std::fs::write(
            ctx.join("alerts-live.json"),
            serde_json::to_vec(&alerts).map_err(|e| e.to_string())?,
        )
        .map_err(|e| e.to_string())?;

        // 3. waterlevels-live.json with region, updated_utc, trend, delta_1h_m, delta_3h_m
        let rivers = json!({
            "updated_utc": now_iso,
            "stations": [{
                "name": "East Bridge",
                "region": "Terengganu",
                "lat": 5.41,
                "lon": 103.11,
                "level_m": 11.2,
                "alert_m": 10.0,
                "status": "Alert",
                "trend": "rising",
                "delta_1h_m": 0.35,
                "delta_3h_m": 0.90,
                "updated_utc": now_iso
            }]
        });
        std::fs::write(
            ctx.join("waterlevels-live.json"),
            serde_json::to_vec(&rivers).map_err(|e| e.to_string())?,
        )
        .map_err(|e| e.to_string())?;

        // 4. shelters-live.json with last_checked_utc and last_changed_utc
        let shelters = json!({
            "last_checked_utc": now_iso,
            "last_changed_utc": changed_iso,
            "points": [{
                "name": "Hall East",
                "region": "Terengganu",
                "lat": 5.42,
                "lon": 103.12,
                "occupants": 40,
                "families": 10,
                "capacity_pct": 25.0
            }]
        });
        std::fs::write(
            ctx.join("shelters-live.json"),
            serde_json::to_vec(&shelters).map_err(|e| e.to_string())?,
        )
        .map_err(|e| e.to_string())?;

        let state = ApiState::open(dir.path())
            .map_err(|e| e.to_string())?
            .with_context_dir(ctx);

        // Verify thermo snap on non-multiple-of-3 steps (7, 8)
        let outlook = run_tool(
            &state,
            "get_storm_outlook",
            json!({ "lat": 5.40, "lon": 103.10, "horizon_hours": 12, "include_thermo": true }),
        )?;
        let steps = outlook["steps"]
            .as_array()
            .ok_or_else(|| "missing steps".to_owned())?;
        assert!(steps.len() >= 2);
        for s in steps {
            assert!(s["mucape_j_kg"].is_number());
            assert!(s["tcwv_mm"].is_number());
            assert!(s["cin_j_kg"].is_number());
            assert_eq!(s["convective_potential"], "high");
        }

        // Verify event_id dedupe collapses moving storm into 1 warning with event_id & explicit state preserved
        let al = run_tool(&state, "list_active_alerts", json!({ "horizon_hours": 6 }))?;
        assert_eq!(al["total_matched"], 1);
        assert_eq!(al["alerts"][0]["event_id"], "ff-N054E1031");
        assert_eq!(al["alerts"][0]["tier"], "warning");
        assert_eq!(al["alerts"][0]["state"], "Terengganu");

        // Verify delta_3h_m / trend / updated_utc & physical_context in get_river_status, get_site_verdict, get_area_briefing
        let rv = run_tool(
            &state,
            "get_river_status",
            json!({ "region": "Terengganu", "min_status": "alert" }),
        )?;
        assert_eq!(rv["stations"][0]["delta_3h_m"], 0.9);
        assert_eq!(rv["stations"][0]["trend"], "rising");
        let sv = run_tool(&state, "get_site_verdict", json!({ "lat": 5.40, "lon": 103.10 }))?;
        assert_eq!(sv["nearby_rivers"][0]["delta_3h_m"], 0.9);
        assert_eq!(sv["nearby_rivers"][0]["trend"], "rising");
        assert!(sv["physical_context"]["peak_mucape_j_kg"].is_number());
        assert!(sv["physical_context"]["min_cin_j_kg"].is_number());
        assert!(sv["physical_context"]["peak_tcwv_mm"].is_number());
        assert!(sv["physical_context"]["dominant_wind_ms"].is_number());
        let ab = run_tool(
            &state,
            "get_area_briefing",
            json!({ "region": "Terengganu", "horizon_hours": 24 }),
        )?;
        assert!(ab["physical_context"]["peak_mucape_j_kg"].is_number());
        assert!(ab["physical_context"]["peak_tcwv_mm"].is_number());

        // Verify relief_centers last_changed_utc & global_qpf run_utc / next_expected_update_utc
        let sh = run_tool(&state, "list_relief_centers", json!({}))?;
        assert_eq!(sh["last_changed_utc"], changed_iso);
        let status = run_tool(&state, "get_system_status", json!({}))?;
        let subs = status["subsystems"]
            .as_array()
            .ok_or_else(|| "missing subsystems".to_owned())?;
        let gqpf = subs
            .iter()
            .find(|s| s["id"] == "global_qpf")
            .ok_or_else(|| "missing global_qpf".to_owned())?;
        assert_eq!(gqpf["freshness"], "fresh");
        assert_eq!(gqpf["run_utc"], run_old_iso);
        assert_eq!(gqpf["next_expected_update_utc"], next_upd_iso);
        let rc = subs
            .iter()
            .find(|s| s["id"] == "relief_centers")
            .ok_or_else(|| "missing relief_centers".to_owned())?;
        assert_eq!(rc["freshness"], "fresh");
        assert_eq!(rc["last_changed_utc"], changed_iso);

        Ok(())
    }

    #[test]
    fn mcp_synoptic_context_and_list_storm_systems() -> Result<(), String> {
        let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
        let ctx = dir.path().join("context");
        let wdir = ctx.join("weather-global");
        std::fs::create_dir_all(&wdir).map_err(|e| e.to_string())?;
        let now_s = now_epoch_secs();
        let now_iso = format_utc_rfc3339(now_s).ok_or_else(|| "fmt now".to_owned())?;

        let syn = json!({
            "schema_version": "synoptic-v1",
            "run_utc": now_iso,
            "agencies_updated_utc": now_iso,
            "steps_h": [0, 24, 48],
            "vortices": [
                {
                    "track_id": "syn-N08E108-h000",
                    "name": "Invest 93B",
                    "agency": "JTWC",
                    "official_wind_kmh": 55,
                    "formation_chance": "MEDIUM",
                    "peak_wind_kmh": 62.0,
                    "intensity_class": "depression",
                    "min_mslp_hpa": 1002.0,
                    "peak_ivt_kg_m_s": 620.0,
                    "fixes": [
                        { "step_h": 0, "lat": 8.0, "lon": 108.0, "min_mslp_hpa": 1006.0, "max_wind_kmh": 54.0, "peak_ivt_kg_m_s": 550.0 },
                        { "step_h": 24, "lat": 6.5, "lon": 105.0, "min_mslp_hpa": 1002.0, "max_wind_kmh": 62.0, "peak_ivt_kg_m_s": 620.0 }
                    ]
                },
                {
                    "track_id": "syn-N50E170-h000",
                    "name": "Bertrand",
                    "agency": "JTWC",
                    "official_wind_kmh": 148,
                    "peak_wind_kmh": 172.0,
                    "intensity_class": "cyclone",
                    "min_mslp_hpa": 940.0,
                    "peak_ivt_kg_m_s": 480.0,
                    "fixes": [
                        { "step_h": 0, "lat": 50.0, "lon": 170.0, "min_mslp_hpa": 940.0, "max_wind_kmh": 172.0 }
                    ]
                }
            ],
            "moisture_zones": [
                { "lat": 5.5, "lon": 103.5, "step_h": 12, "mfc_mm_day": 55.0, "ivt_kg_m_s": 680.0, "ivt_dir_deg": 245.0 }
            ]
        });
        std::fs::write(
            wdir.join("synoptic.json"),
            serde_json::to_vec(&syn).map_err(|e| e.to_string())?,
        )
        .map_err(|e| e.to_string())?;

        let state = ApiState::open(dir.path())
            .map_err(|e| e.to_string())?
            .with_context_dir(ctx);

        // Near point (5.4, 103.1): picks up approaching tropical depression + moisture corridor, excludes distant cyclone
        let sv = run_tool(&state, "get_site_verdict", json!({ "lat": 5.4, "lon": 103.1 }))?;
        assert_eq!(sv["synoptic_context"]["nearby_vortices"].as_array().map(Vec::len), Some(1));
        assert_eq!(sv["synoptic_context"]["nearby_vortices"][0]["track_id"], "syn-N08E108-h000");
        assert_eq!(sv["synoptic_context"]["nearby_vortices"][0]["motion"], "approaching");
        assert_eq!(sv["synoptic_context"]["nearby_vortices"][0]["intensity_trend"], "deepening");
        assert_eq!(sv["synoptic_context"]["nearby_vortices"][0]["regime"], "tropical");
        assert_eq!(sv["synoptic_context"]["moisture_corridor"]["peak_ivt_kg_m_s"], 680.0);

        // Far point (-30.0, -60.0): synoptic_context is null (zero clutter)
        let far = run_tool(&state, "get_site_verdict", json!({ "lat": -30.0, "lon": -60.0 }))?;
        assert!(far["synoptic_context"].is_null());

        // list_storm_systems with radius_km=1200 around (5.4, 103.1) returns only the nearby depression + waypoints + moisture_zones
        let list = run_tool(
            &state,
            "list_storm_systems",
            json!({ "lat": 5.4, "lon": 103.1, "radius_km": 1200, "horizon_hours": 48 }),
        )?;
        assert_eq!(list["total_matched"], 1);
        assert_eq!(list["vortices"][0]["track_id"], "syn-N08E108-h000");
        assert_eq!(list["vortices"][0]["name"], "Invest 93B");
        assert_eq!(list["vortices"][0]["agency"], "JTWC");
        assert_eq!(list["vortices"][0]["official_wind_kmh"], 55.0);
        assert_eq!(list["vortices"][0]["formation_chance"], "MEDIUM");
        assert_eq!(list["vortices"][0]["peak_wind_kmh"], 62.0);
        assert_eq!(list["vortices"][0]["waypoints"][0]["max_wind_kmh"], 54.0);
        assert_eq!(list["agencies_updated_utc"], now_iso);

        // Name filter works without coordinates
        let by_name = run_tool(&state, "list_storm_systems", json!({ "name": "bertrand" }))?;
        assert_eq!(by_name["total_matched"], 1);
        assert_eq!(by_name["vortices"][0]["name"], "Bertrand");
        assert_eq!(by_name["vortices"][0]["official_wind_kmh"], 148.0);
        assert_eq!(list["vortices"][0]["waypoints"].as_array().map(Vec::len), Some(2));
        assert_eq!(list["moisture_zones"].as_array().map(Vec::len), Some(1));

        // get_system_status includes synoptic_systems subsystem
        let st = run_tool(&state, "get_system_status", json!({}))?;
        assert!(
            st["subsystems"]
                .as_array()
                .is_some_and(|arr| arr.iter().any(|s| s["id"] == "synoptic_systems" && s["status"] == "experimental"))
        );
        Ok(())
    }

    #[test]
    fn mcp_trace_downstream_topology_rain_gauges_and_safety() -> Result<(), String> {
        let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
        let ctx = dir.path().join("context");
        let rdir = ctx.join("radar-2km");
        std::fs::create_dir_all(&rdir).map_err(|e| e.to_string())?;
        let now_s = now_epoch_secs();
        let now_iso = format_utc_rfc3339(now_s).ok_or_else(|| "fmt now".to_owned())?;

        // Minimal valid basin-flow-graph.v1.json with 2 reaches, 1 gauge, near-divide tile
        let bfg = json!({
            "schema_version": "basin-flow-graph.v1",
            "generated_utc": now_iso,
            "dem_source": "FABDEM-30m",
            "dem_resolution_m": 30,
            "coverage_bbox": { "south": 4.0, "west": 101.0, "north": 6.5, "east": 103.0 },
            "tile_deg": 0.05,
            "basins": [
                {
                    "basin_id": "basin-alpha",
                    "name": "Alpha River",
                    "outlet_lat": 6.20,
                    "outlet_lon": 102.20,
                    "area_km2": 2140.0,
                    "bbox": [101.5, 4.5, 102.5, 6.25]
                },
                {
                    "basin_id": "basin-beta",
                    "name": "Beta River",
                    "outlet_lat": 4.20,
                    "outlet_lon": 102.50,
                    "area_km2": 1500.0,
                    "bbox": [101.5, 4.0, 102.5, 4.7]
                }
            ],
            "reaches": [
                {
                    "reach_id": "r-001",
                    "basin_id": "basin-alpha",
                    "name": "Upper Alpha",
                    "strahler_order": 4,
                    "downstream_reach_id": "r-002",
                    "confluence_lat": 5.50,
                    "confluence_lon": 102.10,
                    "confluence_label": "Confluence with Main Alpha",
                    "dem_d8_distance_km": 24.5,
                    "head_elev_m": 120.0,
                    "tail_elev_m": 60.0,
                    "mean_slope": 0.0024,
                    "local_area_km2": 600.0,
                    "upstream_area_km2": 600.0,
                    "regulated_by_dam": false,
                    "tidal_backwater_zone": false,
                    "rain_sample_points": [[4.70, 101.85, 0.5], [4.85, 101.95, 0.5]],
                    "gauges": [
                        {
                            "station_id": "G1001",
                            "name": "Upper Alpha Bridge",
                            "lat": 4.80,
                            "lon": 101.92,
                            "dist_from_reach_head_km": 10.2,
                            "snap_distance_km": 0.15,
                            "match_quality": "high"
                        }
                    ],
                    "travel_window_h": null
                },
                {
                    "reach_id": "r-002",
                    "basin_id": "basin-alpha",
                    "name": "Main Alpha",
                    "strahler_order": 5,
                    "downstream_reach_id": null,
                    "dem_d8_distance_km": 40.0,
                    "head_elev_m": 60.0,
                    "tail_elev_m": 1.8,
                    "mean_slope": 0.0014,
                    "local_area_km2": 1540.0,
                    "upstream_area_km2": 2140.0,
                    "regulated_by_dam": false,
                    "tidal_backwater_zone": true,
                    "rain_sample_points": [[5.80, 102.15, 1.0]],
                    "gauges": [],
                    "travel_window_h": null
                }
            ],
            "tile_index": {
                "94_2037": [
                    {
                        "reach_id": "r-001",
                        "basin_id": "basin-alpha",
                        "rep_lat": 4.72,
                        "rep_lon": 101.87,
                        "divide_distance_km": 1.1,
                        "alt_reach_id": "r-002",
                        "alt_basin_id": "basin-beta"
                    }
                ]
            }
        });
        std::fs::write(
            ctx.join("basin-flow-graph.v1.json"),
            serde_json::to_vec(&bfg).map_err(|e| e.to_string())?,
        )
        .map_err(|e| e.to_string())?;

        // Radar steps (-60, 0, +60) for upstream_rain
        let rmeta = json!({
            "issued_utc": now_iso,
            "bounds": [101.0, 4.0, 103.0, 6.5],
            "max_mm_hr": 60.0,
            "steps_min": [-60, 0, 60]
        });
        std::fs::write(
            rdir.join("meta.json"),
            serde_json::to_vec(&rmeta).map_err(|e| e.to_string())?,
        )
        .map_err(|e| e.to_string())?;
        for sm in [-60, 0, 60] {
            write_solid_png(
                &rdir.join(format!("step_{sm}.png")),
                4,
                4,
                png::ColorType::Grayscale,
                &[128],
            )?;
        }

        // Live waterlevels matching station_id G1001
        let rivers = json!({
            "updated_utc": now_iso,
            "stations": [{
                "station_id": "G1001",
                "name": "Upper Alpha Bridge",
                "region": "Alpha State",
                "lat": 4.80,
                "lon": 101.92,
                "level_m": 105.20,
                "alert_m": 108.10,
                "danger_m": 109.70,
                "status": "Normal",
                "trend": "rising",
                "delta_1h_m": 0.45,
                "delta_3h_m": 1.60,
                "updated_utc": now_iso
            }]
        });
        std::fs::write(
            ctx.join("waterlevels-live.json"),
            serde_json::to_vec(&rivers).map_err(|e| e.to_string())?,
        )
        .map_err(|e| e.to_string())?;

        let state = ApiState::open(dir.path())
            .map_err(|e| e.to_string())?
            .with_context_dir(ctx.clone());

        // 1. Trace by (lat, lon) near watershed divide
        let res = run_tool(&state, "trace_downstream", json!({ "lat": 4.72, "lon": 101.87 }))?;
        assert_eq!(res["status"], "ok");
        assert_eq!(res["coverage"], true);
        assert_eq!(res["forecast_status"], "topology_and_observed_only");
        assert_eq!(res["live_gauges_status"], "ok");
        assert_eq!(res["snap"]["near_divide"], true);
        assert_eq!(res["snap"]["alternative_basin"]["basin_id"], "basin-beta");
        assert_eq!(res["upstream_rain"]["source"], "radar-2km");
        assert!(res["upstream_rain"]["past_3h_mean_mm"].as_f64().unwrap_or(0.0) > 0.0);
        assert!(res["upstream_rain"]["next_3h_mean_mm"].as_f64().unwrap_or(0.0) > 0.0);
        assert_eq!(res["downstream_chain"].as_array().map(Vec::len), Some(2));
        let g0 = &res["downstream_chain"][0]["gauges"][0];
        assert_eq!(g0["station_id"], "G1001");
        assert_eq!(g0["headroom_to_alert_m"], 2.9);
        assert_eq!(g0["headroom_to_danger_m"], 4.5);
        assert_eq!(g0["delta_3h_m"], 1.6);
        assert!(res["downstream_chain"][0]["hydraulic_travel_window_h"].is_null());

        // Ensure zero fabricated forecast keys exist anywhere in the topology-only payload
        let raw_text = serde_json::to_string(&res).map_err(|e| e.to_string())?;
        for forbidden in [
            "predicted_stage_m",
            "predicted_status",
            "eta_to_alert_h",
            "eta_to_danger_h",
            "peak_discharge_m3_s",
        ] {
            assert!(!raw_text.contains(forbidden), "forbidden key {forbidden} present");
        }

        // 2. Trace by station_id & unknown station_id -> station_not_found
        let by_sid = run_tool(&state, "trace_downstream", json!({ "station_id": "G1001" }))?;
        assert_eq!(by_sid["status"], "ok");
        assert_eq!(by_sid["snap"]["reach_id"], "r-001");
        let bad_sid = run_tool(
            &state,
            "trace_downstream",
            json!({ "station_id": "DOES_NOT_EXIST_999" }),
        )?;
        assert_eq!(bad_sid["status"], "station_not_found");
        assert_eq!(bad_sid["coverage"], true);

        // 2b. When radar has only [0, 60] (no negative steps), past_3h_* must be null (never fabricated from t=0)
        let rmeta_no_past = json!({
            "issued_utc": now_iso,
            "bounds": [101.0, 4.0, 103.0, 6.5],
            "max_mm_hr": 60.0,
            "steps_min": [0, 60]
        });
        std::fs::write(
            rdir.join("meta.json"),
            serde_json::to_vec(&rmeta_no_past).map_err(|e| e.to_string())?,
        )
        .map_err(|e| e.to_string())?;
        let no_past = run_tool(&state, "trace_downstream", json!({ "lat": 4.72, "lon": 101.87 }))?;
        assert!(no_past["upstream_rain"]["past_3h_mean_mm"].is_null());
        assert!(no_past["upstream_rain"]["past_3h_max_mm"].is_null());
        assert!(no_past["upstream_rain"]["next_3h_mean_mm"].as_f64().unwrap_or(0.0) > 0.0);

        // 2c. Stale radar (>30 min) is skipped instead of served
        let stale_iso = format_utc_rfc3339(now_s - 3600).ok_or_else(|| "fmt stale".to_owned())?;
        let rmeta_stale = json!({
            "issued_utc": stale_iso,
            "bounds": [101.0, 4.0, 103.0, 6.5],
            "max_mm_hr": 60.0,
            "steps_min": [-60, 0, 60]
        });
        std::fs::write(
            rdir.join("meta.json"),
            serde_json::to_vec(&rmeta_stale).map_err(|e| e.to_string())?,
        )
        .map_err(|e| e.to_string())?;
        let stale_res = run_tool(&state, "trace_downstream", json!({ "lat": 4.72, "lon": 101.87 }))?;
        assert!(stale_res["upstream_rain"].is_null());

        // 3. Out-of-coverage coordinate
        let ooc = run_tool(&state, "trace_downstream", json!({ "lat": 25.0, "lon": 120.0 }))?;
        assert_eq!(ooc["status"], "no_basin_graph_coverage");
        assert_eq!(ooc["coverage"], false);

        // 4. get_system_status registers basin_flow_graph subsystem
        let st = run_tool(&state, "get_system_status", json!({}))?;
        assert!(st["subsystems"].as_array().is_some_and(|arr| {
            arr.iter()
                .any(|s| s["id"] == "basin_flow_graph" && s["status"] == "active")
        }));

        // 5. Missing waterlevels degrades cleanly (topology intact, live_gauges_status=unavailable)
        std::fs::remove_file(ctx.join("waterlevels-live.json")).map_err(|e| e.to_string())?;
        let degraded = run_tool(&state, "trace_downstream", json!({ "station_id": "G1001" }))?;
        assert_eq!(degraded["status"], "ok");
        assert_eq!(degraded["live_gauges_status"], "unavailable");
        assert!(degraded["downstream_chain"][0]["gauges"][0].get("level_m").is_none());

        Ok(())
    }

    #[test]
    fn mcp_ibf_alert_fields_and_filtering() -> Result<(), String> {
        let (_tmp, state) = build_fixture_state()?;
        let ctx = state
            .context_dir
            .clone()
            .ok_or_else(|| "missing context_dir".to_owned())?;
        let now_s = now_epoch_secs();
        let now_iso = format_utc_rfc3339(now_s).ok_or_else(|| "fmt now".to_owned())?;
        let alerts_doc = json!({
            "version": "alerts-v1",
            "cycle_id": "ibf-test",
            "issued_utc": now_iso,
            "frames": [{
                "valid_ms": now_s * 1000,
                "lead_min": 0,
                "source": "obs",
                "alerts": [
                    {
                        "event_id": "ev-red",
                        "lat": 4.7,
                        "lon": 103.3,
                        "radius_km": 10.0,
                        "tier": "warning",
                        "ibf_tier": "RED",
                        "severity": "DANGER",
                        "ibi_score": 12.834,
                        "runoff_q_mm": 38.381,
                        "api_72h_mm": 252.74,
                        "hydro_escalated": true,
                        "jps_status": "DANGER",
                        "peak_mm_hr": 40.5,
                        "label": "Alpha Basin, Eastland"
                    },
                    {
                        "event_id": "ev-amber",
                        "lat": 5.1,
                        "lon": 102.9,
                        "radius_km": 10.0,
                        "tier": "watch",
                        "ibf_tier": "amber",
                        "severity": "warning",
                        "ibi_score": 6.2,
                        "runoff_q_mm": 18.4,
                        "api_72h_mm": 120.0,
                        "hydro_escalated": false,
                        "hydro_status": "warning",
                        "peak_mm_hr": 22.0,
                        "label": "Beta Basin, Eastland"
                    },
                    {
                        "event_id": "ev-yellow",
                        "lat": 5.5,
                        "lon": 102.5,
                        "radius_km": 10.0,
                        "tier": "watch",
                        "ibf_tier": "yellow",
                        "severity": "advisory",
                        "ibi_score": 3.1,
                        "peak_mm_hr": 25.0,
                        "label": "Gamma Basin, Eastland"
                    },
                    {
                        "event_id": "ev-legacy",
                        "lat": 6.0,
                        "lon": 102.2,
                        "radius_km": 10.0,
                        "tier": "warning",
                        "peak_mm_hr": 30.0,
                        "label": "Legacy Basin, Eastland"
                    }
                ]
            }]
        });
        std::fs::write(
            ctx.join("alerts-live.json"),
            serde_json::to_vec(&alerts_doc).map_err(|e| e.to_string())?,
        )
        .map_err(|e| e.to_string())?;

        // Default list returns all 4 alerts, sorted with red before legacy warning/amber before yellow.
        let all = run_tool(&state, "list_active_alerts", json!({ "horizon_hours": 6 }))?;
        assert_eq!(all["total_matched"], 4);
        let arr = all["alerts"].as_array().ok_or_else(|| "alerts array".to_owned())?;
        assert_eq!(arr[0]["event_id"], "ev-red");
        assert_eq!(arr[0]["ibf_tier"], "red");
        assert_eq!(arr[0]["severity"], "danger");
        assert_eq!(arr[0]["ibi_score"], 12.83);
        assert_eq!(arr[0]["runoff_q_mm"], 38.38);
        assert_eq!(arr[0]["api_72h_mm"], 252.74);
        assert_eq!(arr[0]["hydro_escalated"], true);
        assert_eq!(arr[0]["hydro_status"], "danger");
        assert!(arr[0].get("jps_status").is_none());

        // Legacy alert omits absent IBF fields cleanly.
        let legacy = arr
            .iter()
            .find(|a| a["event_id"] == "ev-legacy")
            .ok_or_else(|| "missing legacy".to_owned())?;
        assert_eq!(legacy["tier"], "warning");
        assert!(legacy.get("ibf_tier").is_none());
        assert!(legacy.get("severity").is_none());
        assert!(legacy.get("ibi_score").is_none());
        assert!(legacy.get("hydro_escalated").is_none());
        assert!(legacy.get("hydro_status").is_none());

        // ibf_tier ordering: amber outranks yellow even when yellow has higher peak_mm_hr.
        let amber_idx = arr
            .iter()
            .position(|a| a["event_id"] == "ev-amber")
            .ok_or_else(|| "missing amber".to_owned())?;
        let yellow_idx = arr
            .iter()
            .position(|a| a["event_id"] == "ev-yellow")
            .ok_or_else(|| "missing yellow".to_owned())?;
        assert!(amber_idx < yellow_idx);

        // ibf_tier filter isolates individual tiers.
        let only_amber = run_tool(
            &state,
            "list_active_alerts",
            json!({ "ibf_tier": "amber", "horizon_hours": 6 }),
        )?;
        assert_eq!(only_amber["total_matched"], 1);
        assert_eq!(only_amber["alerts"][0]["event_id"], "ev-amber");
        assert_eq!(only_amber["alerts"][0]["hydro_status"], "warning");
        assert_eq!(only_amber["alerts"][0]["hydro_escalated"], false);

        let only_yellow = run_tool(
            &state,
            "list_active_alerts",
            json!({ "ibf_tier": "yellow", "horizon_hours": 6 }),
        )?;
        assert_eq!(only_yellow["total_matched"], 1);
        assert_eq!(only_yellow["alerts"][0]["event_id"], "ev-yellow");
        assert_eq!(only_yellow["alerts"][0]["severity"], "advisory");

        // Existing tier filter remains backwards-compatible.
        let only_warning = run_tool(
            &state,
            "list_active_alerts",
            json!({ "tier": "warning", "horizon_hours": 6 }),
        )?;
        assert_eq!(only_warning["total_matched"], 2);

        // Invalid ibf_tier is rejected.
        assert!(run_tool(&state, "list_active_alerts", json!({ "ibf_tier": "purple" })).is_err());

        // get_site_verdict propagates IBF fields on matched active_alerts.
        let sv = run_tool(&state, "get_site_verdict", json!({ "lat": 4.7, "lon": 103.3 }))?;
        let sv_alert = &sv["active_alerts"][0];
        assert_eq!(sv_alert["ibf_tier"], "red");
        assert_eq!(sv_alert["severity"], "danger");
        assert_eq!(sv_alert["ibi_score"], 12.83);
        assert_eq!(sv_alert["hydro_escalated"], true);
        assert_eq!(sv_alert["hydro_status"], "danger");

        // get_area_briefing propagates IBF fields via list_active_alerts.
        let br = run_tool(
            &state,
            "get_area_briefing",
            json!({ "region": "Eastland", "horizon_hours": 6 }),
        )?;
        assert_eq!(br["top_alerts"][0]["ibf_tier"], "red");
        assert_eq!(br["top_alerts"][0]["hydro_status"], "danger");

        Ok(())
    }

    #[test]
    fn mcp_trace_downstream_prefers_atlas_corridor_mainstem_over_closer_tributary()
    -> Result<(), String> {
        let (_tmp, state) = build_fixture_state()?;
        let ctx_dir = state.context_dir.as_deref().unwrap();

        // Build synthetic hydro-corridors.geojson with a wide mainstem corridor covering (2.01, 112.85).
        let atlas_dir = ctx_dir.join("river-atlas/compiled");
        std::fs::create_dir_all(&atlas_dir).map_err(|e| e.to_string())?;
        let geojson = json!({
            "type": "FeatureCollection",
            "features": [
                {
                    "type": "Feature",
                    "properties": {
                        "kind": "corridor",
                        "reach_id": 3009,
                        "river_id": "river:1:alpha",
                        "river_name": "Alpha Mainstem",
                        "width_m": 280.0
                    },
                    "geometry": {
                        "type": "Polygon",
                        "coordinates": [[
                            [112.845, 2.005],
                            [112.855, 2.005],
                            [112.855, 2.015],
                            [112.845, 2.015],
                            [112.845, 2.005]
                        ]]
                    }
                },
                {
                    "type": "Feature",
                    "properties": {
                        "kind": "centerline",
                        "reach_id": 3009,
                        "river_id": "river:1:alpha",
                        "river_name": "Alpha Mainstem",
                        "width_m": 280.0
                    },
                    "geometry": {
                        "type": "LineString",
                        "coordinates": [
                            [112.850, 2.005],
                            [112.850, 2.015]
                        ]
                    }
                }
            ]
        });
        std::fs::write(
            atlas_dir.join("hydro-corridors.geojson"),
            serde_json::to_string(&geojson).map_err(|e| e.to_string())?,
        )
        .map_err(|e| e.to_string())?;

        // Build BasinFlowGraph where an unrelated order-1 creek is MUCH closer than the mainstem rep point.
        let mut tile_index: std::collections::BTreeMap<String, Vec<arus_hydraulics::TileReachEntry>> =
            std::collections::BTreeMap::new();
        let ti = (2.01_f64 / 0.05).floor() as i64;
        let tj = (112.85_f64 / 0.05).floor() as i64;
        tile_index.insert(
            format!("{ti}:{tj}"),
            vec![
                arus_hydraulics::TileReachEntry {
                    reach_id: "b_side:1".into(),
                    basin_id: "b_side".into(),
                    rep_lat: 2.0102,
                    rep_lon: 112.8502,
                    divide_distance_km: Some(0.5),
                    alt_reach_id: Some("b_main:200".into()),
                    alt_basin_id: Some("b_main".into()),
                },
                arus_hydraulics::TileReachEntry {
                    reach_id: "b_main:200".into(),
                    basin_id: "b_main".into(),
                    rep_lat: 2.020,
                    rep_lon: 112.860,
                    divide_distance_km: None,
                    alt_reach_id: None,
                    alt_basin_id: None,
                },
            ],
        );
        let graph = arus_hydraulics::BasinFlowGraph {
            schema_version: arus_hydraulics::BASIN_FLOW_GRAPH_SCHEMA_VERSION.into(),
            generated_utc: "2026-12-31T00:00:00Z".into(),
            graph_revision: None,
            terrain_revision: None,
            atlas_revision: None,
            manifest_sha256: None,
            legacy_compat: true,
            dem_source: "synthetic".into(),
            dem_resolution_m: 30,
            coverage_bbox: arus_hydraulics::CoverageBbox {
                south: 1.9,
                west: 112.7,
                north: 2.2,
                east: 113.0,
            },
            tile_deg: 0.05,
            basins: vec![
                arus_hydraulics::BasinFlowBasin {
                    basin_id: "b_side".into(),
                    name: "Side Creek Basin".into(),
                    outlet_lat: 2.01,
                    outlet_lon: 112.85,
                    area_km2: 130.5,
                    bbox: [112.7, 1.9, 113.0, 2.2],
                },
                arus_hydraulics::BasinFlowBasin {
                    basin_id: "b_main".into(),
                    name: "Alpha Basin".into(),
                    outlet_lat: 2.02,
                    outlet_lon: 112.86,
                    area_km2: 12000.0,
                    bbox: [112.7, 1.9, 113.0, 2.2],
                },
            ],
            reaches: vec![
                arus_hydraulics::BasinFlowReach {
                    reach_id: "b_side:1".into(),
                    basin_id: "b_side".into(),
                    subbasin_id: None,
                    name: "Small Side Creek".into(),
                    strahler_order: 1,
                    downstream_reach_id: None,
                    terminal_kind: None,
                    terminal_confidence: None,
                    graph_terminal: None,
                    drainage_destination: None,
                    hydraulic_boundary: None,
                    terminal_evidence: None,
                    ownership_status: None,
                    ownership_method: None,
                    terrain_resolution_m: None,
                    confluence_lat: None,
                    confluence_lon: None,
                    confluence_label: None,
                    dem_d8_distance_km: 2.0,
                    chainage_start_m: None,
                    chainage_end_m: None,
                    head_elev_m: 50.0,
                    tail_elev_m: 40.0,
                    mean_slope: 0.005,
                    local_area_km2: 130.5,
                    upstream_area_km2: 130.5,
                    catchment_area_source: None,
                    regulated_by_dam: false,
                    tidal_backwater_zone: false,
                    rain_sample_points: vec![[2.01, 112.85, 1.0]],
                    rain_cell_weights: vec![],
                    gauges: vec![],
                    travel_window_h: None,
                },
                arus_hydraulics::BasinFlowReach {
                    reach_id: "b_main:200".into(),
                    basin_id: "b_main".into(),
                    subbasin_id: None,
                    name: "Alpha Mainstem".into(),
                    strahler_order: 5,
                    downstream_reach_id: None,
                    terminal_kind: None,
                    terminal_confidence: None,
                    graph_terminal: None,
                    drainage_destination: None,
                    hydraulic_boundary: None,
                    terminal_evidence: None,
                    ownership_status: None,
                    ownership_method: None,
                    terrain_resolution_m: None,
                    confluence_lat: None,
                    confluence_lon: None,
                    confluence_label: None,
                    dem_d8_distance_km: 15.0,
                    chainage_start_m: None,
                    chainage_end_m: None,
                    head_elev_m: 20.0,
                    tail_elev_m: 10.0,
                    mean_slope: 0.0007,
                    local_area_km2: 800.0,
                    upstream_area_km2: 12000.0,
                    catchment_area_source: None,
                    regulated_by_dam: false,
                    tidal_backwater_zone: false,
                    rain_sample_points: vec![[2.02, 112.86, 1.0]],
                    rain_cell_weights: vec![],
                    gauges: vec![],
                    travel_window_h: None,
                },
            ],
            tile_index,
        };
        std::fs::write(
            ctx_dir.join("basin-flow-graph.v1.json"),
            serde_json::to_string(&graph).map_err(|e| e.to_string())?,
        )
        .map_err(|e| e.to_string())?;

        let res = run_tool(
            &state,
            "trace_downstream",
            json!({ "lat": 2.01, "lon": 112.8501 }),
        )?;
        assert_eq!(res["status"], "ok");
        assert_eq!(res["crosswalk_status"], "canonical_corridor_match");
        assert_eq!(res["snap_source"], "atlas_corridor");
        assert_eq!(res["atlas_identity"]["in_corridor"], true);
        assert_eq!(res["atlas_identity"]["reach_id"], 3009);
        assert_eq!(res["snap"]["reach_id"], "b_main:200");
        assert_eq!(res["snap"]["reach_name"], "Alpha Mainstem");
        assert_eq!(res["snap"]["near_divide"], false);

        Ok(())
    }

    #[test]
    fn mcp_trace_downstream_v2_direct_atlas_reach_lookup() -> Result<(), String> {
        let (_tmp, state) = build_fixture_state()?;
        let ctx_dir = state.context_dir.as_deref().unwrap();

        let atlas_dir = ctx_dir.join("river-atlas/compiled");
        std::fs::create_dir_all(&atlas_dir).map_err(|e| e.to_string())?;
        let geojson = json!({
            "type": "FeatureCollection",
            "features": [
                {
                    "type": "Feature",
                    "properties": {
                        "kind": "corridor",
                        "reach_id": 3009,
                        "river_id": "river:1:alpha",
                        "river_name": "Alpha Mainstem",
                        "width_m": 280.0
                    },
                    "geometry": {
                        "type": "Polygon",
                        "coordinates": [[
                            [112.845, 2.005],
                            [112.855, 2.005],
                            [112.855, 2.015],
                            [112.845, 2.015],
                            [112.845, 2.005]
                        ]]
                    }
                },
                {
                    "type": "Feature",
                    "properties": {
                        "kind": "centerline",
                        "reach_id": 3009,
                        "river_id": "river:1:alpha",
                        "river_name": "Alpha Mainstem",
                        "width_m": 280.0
                    },
                    "geometry": {
                        "type": "LineString",
                        "coordinates": [[112.850, 2.005], [112.850, 2.015]]
                    }
                }
            ]
        });
        std::fs::write(
            atlas_dir.join("hydro-corridors.geojson"),
            serde_json::to_string(&geojson).map_err(|e| e.to_string())?,
        )
        .map_err(|e| e.to_string())?;

        // Write v2 graph containing direct `atlas:3009` reach (even absent from tile_index).
        let graph = arus_hydraulics::BasinFlowGraph {
            schema_version: "basin-flow-graph.v2".into(),
            generated_utc: "2026-12-31T00:00:00Z".into(),
            graph_revision: None,
            terrain_revision: None,
            atlas_revision: None,
            manifest_sha256: None,
            legacy_compat: true,
            dem_source: "synthetic".into(),
            dem_resolution_m: 30,
            coverage_bbox: arus_hydraulics::CoverageBbox {
                south: 1.9,
                west: 112.7,
                north: 2.2,
                east: 113.0,
            },
            tile_deg: 0.05,
            basins: vec![arus_hydraulics::BasinFlowBasin {
                basin_id: "b_main".into(),
                name: "Alpha Basin".into(),
                outlet_lat: 2.02,
                outlet_lon: 112.86,
                area_km2: 12000.0,
                bbox: [112.7, 1.9, 113.0, 2.2],
            }],
            reaches: vec![arus_hydraulics::BasinFlowReach {
                reach_id: "atlas:3009".into(),
                basin_id: "b_main".into(),
                subbasin_id: Some("b_main_upper".into()),
                name: "Alpha Mainstem".into(),
                strahler_order: 5,
                downstream_reach_id: Some("atlas:3010".into()),
                terminal_kind: None,
                terminal_confidence: None,
                graph_terminal: None,
                drainage_destination: None,
                hydraulic_boundary: None,
                terminal_evidence: None,
                ownership_status: None,
                ownership_method: None,
                terrain_resolution_m: None,
                confluence_lat: None,
                confluence_lon: None,
                confluence_label: None,
                dem_d8_distance_km: 15.0,
                chainage_start_m: None,
                chainage_end_m: None,
                head_elev_m: 20.0,
                tail_elev_m: 10.0,
                mean_slope: 0.0007,
                local_area_km2: 800.0,
                upstream_area_km2: 12000.0,
                catchment_area_source: Some("dem_watershed".into()),
                regulated_by_dam: false,
                tidal_backwater_zone: false,
                rain_sample_points: vec![],
                rain_cell_weights: vec![[2.01, 112.85, 1.0]],
                gauges: vec![],
                travel_window_h: None,
            }, arus_hydraulics::BasinFlowReach {
                reach_id: "atlas:3010".into(),
                basin_id: "b_main".into(),
                subbasin_id: Some("b_main_lower".into()),
                name: "Alpha Mainstem".into(),
                strahler_order: 5,
                downstream_reach_id: None,
                terminal_kind: Some(arus_hydraulics::TerminalKind::OceanOutlet),
                terminal_confidence: None,
                graph_terminal: None,
                drainage_destination: None,
                hydraulic_boundary: None,
                terminal_evidence: None,
                ownership_status: None,
                ownership_method: None,
                terrain_resolution_m: None,
                confluence_lat: None,
                confluence_lon: None,
                confluence_label: None,
                dem_d8_distance_km: 12.0,
                chainage_start_m: None,
                chainage_end_m: None,
                head_elev_m: 10.0,
                tail_elev_m: 0.5,
                mean_slope: 0.0008,
                local_area_km2: 500.0,
                upstream_area_km2: 12500.0,
                catchment_area_source: Some("unknown".into()),
                regulated_by_dam: false,
                tidal_backwater_zone: true,
                rain_sample_points: vec![],
                rain_cell_weights: vec![],
                gauges: vec![],
                travel_window_h: None,
            }],
            tile_index: std::collections::BTreeMap::new(),
        };
        std::fs::write(
            ctx_dir.join("basin-flow-graph.v3.json"),
            serde_json::to_string(&graph).map_err(|e| e.to_string())?,
        )
        .map_err(|e| e.to_string())?;

        let res = run_tool(
            &state,
            "trace_downstream",
            json!({ "lat": 2.01, "lon": 112.8501 }),
        )?;
        assert_eq!(res["status"], "ok");
        assert_eq!(res["crosswalk_status"], "canonical_corridor_match");
        assert_eq!(res["snap_source"], "atlas_corridor");
        assert_eq!(res["snap"]["reach_id"], "atlas:3009");
        assert_eq!(res["snap"]["subbasin_id"], "b_main_upper");
        assert_eq!(res["snap"]["terminal_kind"], "ocean_outlet");
        assert_eq!(res["snap"]["catchment_area_source"], "dem_watershed");
        assert_eq!(res["snap"]["catchment_area_km2"], 12000.0);
        assert_eq!(res["downstream_chain"].as_array().unwrap().len(), 2);
        assert_eq!(res["downstream_chain"][1]["terminal_kind"], "ocean_outlet");

        // Unknown catchment_area_source must emit null area, never a synthetic number.
        let res_unknown = run_tool(
            &state,
            "trace_downstream",
            json!({ "lat": 2.01, "lon": 112.8501 }),
        )?;
        assert!(res_unknown["downstream_chain"].as_array().unwrap().len() == 2);
        Ok(())
    }

    #[test]
    fn mcp_trace_downstream_unknown_catchment_area_emits_null() -> Result<(), String> {
        let (_tmp, state) = build_fixture_state()?;
        let ctx_dir = state.context_dir.as_deref().unwrap();
        let mut tile_index = std::collections::BTreeMap::new();
        tile_index.insert(
            "40_2257".to_owned(),
            vec![arus_hydraulics::TileReachEntry {
                reach_id: "atlas:42".into(),
                basin_id: "b_main".into(),
                rep_lat: 2.01,
                rep_lon: 112.85,
                divide_distance_km: None,
                alt_reach_id: None,
                alt_basin_id: None,
            }],
        );
        let graph = arus_hydraulics::BasinFlowGraph {
            schema_version: "basin-flow-graph.v3".into(),
            generated_utc: "2026-12-31T00:00:00Z".into(),
            graph_revision: None,
            terrain_revision: None,
            atlas_revision: None,
            manifest_sha256: None,
            legacy_compat: true,
            dem_source: "synthetic".into(),
            dem_resolution_m: 30,
            coverage_bbox: arus_hydraulics::CoverageBbox {
                south: 1.9,
                west: 112.7,
                north: 2.2,
                east: 113.0,
            },
            tile_deg: 0.05,
            basins: vec![arus_hydraulics::BasinFlowBasin {
                basin_id: "b_main".into(),
                name: "Alpha Basin".into(),
                outlet_lat: 2.02,
                outlet_lon: 112.86,
                area_km2: 100.0,
                bbox: [112.7, 1.9, 113.0, 2.2],
            }],
            reaches: vec![arus_hydraulics::BasinFlowReach {
                reach_id: "atlas:42".into(),
                basin_id: "b_main".into(),
                subbasin_id: Some("b_main_0".into()),
                name: "Alpha Creek".into(),
                strahler_order: 2,
                downstream_reach_id: None,
                terminal_kind: Some(arus_hydraulics::TerminalKind::Unresolved),
                terminal_confidence: None,
                graph_terminal: None,
                drainage_destination: None,
                hydraulic_boundary: None,
                terminal_evidence: None,
                ownership_status: None,
                ownership_method: None,
                terrain_resolution_m: None,
                confluence_lat: None,
                confluence_lon: None,
                confluence_label: None,
                dem_d8_distance_km: 5.0,
                chainage_start_m: None,
                chainage_end_m: None,
                head_elev_m: 10.0,
                tail_elev_m: 5.0,
                mean_slope: 0.001,
                local_area_km2: 12.0,
                upstream_area_km2: 12.0,
                catchment_area_source: Some("unknown".into()),
                regulated_by_dam: false,
                tidal_backwater_zone: false,
                rain_sample_points: vec![],
                rain_cell_weights: vec![],
                gauges: vec![],
                travel_window_h: None,
            }],
            tile_index,
        };
        std::fs::write(
            ctx_dir.join("basin-flow-graph.v3.json"),
            serde_json::to_string(&graph).map_err(|e| e.to_string())?,
        )
        .map_err(|e| e.to_string())?;
        let res = run_tool(
            &state,
            "trace_downstream",
            json!({ "lat": 2.01, "lon": 112.85 }),
        )?;
        assert_eq!(res["status"], "ok");
        assert_eq!(res["snap"]["catchment_area_source"], "unknown");
        assert!(res["snap"]["catchment_area_km2"].is_null());
        assert_eq!(res["snap"]["terminal_kind"], "unresolved");
        Ok(())
    }

    #[test]
    fn mcp_trace_downstream_segmented_atlas_parent_picks_nearest_segment() -> Result<(), String> {
        let (_tmp, state) = build_fixture_state()?;
        let ctx_dir = state.context_dir.as_deref().unwrap();

        let atlas_dir = ctx_dir.join("river-atlas/compiled");
        std::fs::create_dir_all(&atlas_dir).map_err(|e| e.to_string())?;
        let geojson = json!({
            "type": "FeatureCollection",
            "features": [
                {
                    "type": "Feature",
                    "properties": {
                        "kind": "corridor",
                        "reach_id": 3009,
                        "river_id": "river:1:alpha",
                        "river_name": "Alpha Mainstem",
                        "width_m": 280.0
                    },
                    "geometry": {
                        "type": "Polygon",
                        "coordinates": [[
                            [112.845, 2.005],
                            [112.855, 2.005],
                            [112.855, 2.015],
                            [112.845, 2.015],
                            [112.845, 2.005]
                        ]]
                    }
                }
            ]
        });
        std::fs::write(
            atlas_dir.join("hydro-corridors.geojson"),
            serde_json::to_string(&geojson).map_err(|e| e.to_string())?,
        )
        .map_err(|e| e.to_string())?;

        let mk_seg = |seg: usize, lat: f64, ds: Option<&str>, tk: Option<arus_hydraulics::TerminalKind>| {
            arus_hydraulics::BasinFlowReach {
                reach_id: format!("atlas:3009#{seg}"),
                basin_id: "b_main".into(),
                subbasin_id: Some(if seg < 2 { "b_main_upper".into() } else { "b_main_lower".into() }),
                name: "Alpha Mainstem".into(),
                strahler_order: 5,
                downstream_reach_id: ds.map(str::to_owned),
                terminal_kind: tk,
                terminal_confidence: None,
                graph_terminal: None,
                drainage_destination: None,
                hydraulic_boundary: None,
                terminal_evidence: None,
                ownership_status: None,
                ownership_method: None,
                terrain_resolution_m: None,
                confluence_lat: None,
                confluence_lon: None,
                confluence_label: None,
                dem_d8_distance_km: 15.0,
                chainage_start_m: Some((seg as f64) * 15_000.0),
                chainage_end_m: Some(((seg + 1) as f64) * 15_000.0),
                head_elev_m: 30.0 - (seg as f64) * 10.0,
                tail_elev_m: 20.0 - (seg as f64) * 10.0,
                mean_slope: 0.0007,
                local_area_km2: 250.0,
                upstream_area_km2: 250.0 * (seg as f64 + 1.0),
                catchment_area_source: Some("dem_watershed".into()),
                regulated_by_dam: false,
                tidal_backwater_zone: seg == 2,
                rain_sample_points: vec![[lat, 112.85, 1.0]],
                rain_cell_weights: vec![[lat, 112.85, 1.0]],
                gauges: vec![],
                travel_window_h: None,
            }
        };

        let graph = arus_hydraulics::BasinFlowGraph {
            schema_version: "basin-flow-graph.v3".into(),
            generated_utc: "2026-12-31T00:00:00Z".into(),
            graph_revision: None,
            terrain_revision: None,
            atlas_revision: None,
            manifest_sha256: None,
            legacy_compat: true,
            dem_source: "synthetic".into(),
            dem_resolution_m: 30,
            coverage_bbox: arus_hydraulics::CoverageBbox {
                south: 1.9,
                west: 112.7,
                north: 2.5,
                east: 113.0,
            },
            tile_deg: 0.05,
            basins: vec![arus_hydraulics::BasinFlowBasin {
                basin_id: "b_main".into(),
                name: "Alpha Basin".into(),
                outlet_lat: 2.30,
                outlet_lon: 112.85,
                area_km2: 750.0,
                bbox: [112.7, 1.9, 113.0, 2.5],
            }],
            reaches: vec![
                mk_seg(0, 2.01, Some("atlas:3009#1"), None),
                mk_seg(1, 2.15, Some("atlas:3009#2"), None),
                mk_seg(2, 2.30, None, Some(arus_hydraulics::TerminalKind::OceanOutlet)),
            ],
            tile_index: std::collections::BTreeMap::new(),
        };
        std::fs::write(
            ctx_dir.join("basin-flow-graph.v3.json"),
            serde_json::to_string(&graph).map_err(|e| e.to_string())?,
        )
        .map_err(|e| e.to_string())?;

        let res = run_tool(
            &state,
            "trace_downstream",
            json!({ "lat": 2.0101, "lon": 112.8501 }),
        )?;
        assert_eq!(res["status"], "ok");
        assert_eq!(res["crosswalk_status"], "canonical_corridor_match");
        assert_eq!(res["snap"]["reach_id"], "atlas:3009#0");
        assert_eq!(res["snap"]["terminal_kind"], "ocean_outlet");
        let chain = res["downstream_chain"].as_array().unwrap();
        assert_eq!(chain.len(), 3);
        assert_eq!(chain[0]["reach_id"], "atlas:3009#0");
        assert_eq!(chain[1]["reach_id"], "atlas:3009#1");
        assert_eq!(chain[2]["reach_id"], "atlas:3009#2");
        assert_eq!(chain[2]["terminal_kind"], "ocean_outlet");
        Ok(())
    }

    #[test]
    fn mcp_trace_downstream_p3_end_to_end_bench() -> Result<(), String> {
        let (_tmp, state) = build_fixture_state()?;
        let ctx_dir = state.context_dir.as_deref().unwrap();

        let atlas_dir = ctx_dir.join("river-atlas/compiled");
        std::fs::create_dir_all(&atlas_dir).map_err(|e| e.to_string())?;
        let geojson = json!({
            "type": "FeatureCollection",
            "features": [
                {
                    "type": "Feature",
                    "properties": {
                        "kind": "corridor",
                        "reach_id": 3009,
                        "river_id": "river:1:alpha",
                        "river_name": "Alpha Mainstem",
                        "width_m": 280.0
                    },
                    "geometry": {
                        "type": "Polygon",
                        "coordinates": [[
                            [112.845, 2.005],
                            [112.855, 2.005],
                            [112.855, 2.150],
                            [112.845, 2.150],
                            [112.845, 2.005]
                        ]]
                    }
                },
                {
                    "type": "Feature",
                    "properties": {
                        "kind": "centerline",
                        "reach_id": 3009,
                        "river_id": "river:1:alpha",
                        "river_name": "Alpha Mainstem",
                        "width_m": 280.0
                    },
                    "geometry": {
                        "type": "LineString",
                        "coordinates": [[112.850, 2.005], [112.850, 2.150]]
                    }
                }
            ]
        });
        std::fs::write(
            atlas_dir.join("hydro-corridors.geojson"),
            serde_json::to_string(&geojson).map_err(|e| e.to_string())?,
        )
        .map_err(|e| e.to_string())?;

        // 200-segment chain with exact chainage intervals (100 m each = 20 km total).
        let mut reaches = Vec::with_capacity(200);
        for seg in 0..200usize {
            let ds = if seg + 1 < 200 {
                Some(format!("atlas:3009#{}", seg + 1))
            } else {
                None
            };
            let tk = if seg + 1 == 200 {
                Some(arus_hydraulics::TerminalKind::OceanOutlet)
            } else {
                None
            };
            reaches.push(arus_hydraulics::BasinFlowReach {
                reach_id: format!("atlas:3009#{seg}"),
                basin_id: "b_main".into(),
                subbasin_id: Some(if seg < 100 { "b_upper".into() } else { "b_lower".into() }),
                name: "Alpha Mainstem".into(),
                strahler_order: 5,
                downstream_reach_id: ds,
                terminal_kind: tk,
                terminal_confidence: None,
                graph_terminal: None,
                drainage_destination: None,
                hydraulic_boundary: None,
                terminal_evidence: None,
                ownership_status: None,
                ownership_method: None,
                terrain_resolution_m: None,
                confluence_lat: None,
                confluence_lon: None,
                confluence_label: None,
                dem_d8_distance_km: 0.1,
                chainage_start_m: Some((seg as f64) * 100.0),
                chainage_end_m: Some(((seg + 1) as f64) * 100.0),
                head_elev_m: 40.0 - (seg as f64) * 0.15,
                tail_elev_m: 39.85 - (seg as f64) * 0.15,
                mean_slope: 0.0015,
                local_area_km2: 12.5,
                upstream_area_km2: 12.5 * (seg as f64 + 1.0),
                catchment_area_source: Some("dem_net_v3_partition".into()),
                regulated_by_dam: false,
                tidal_backwater_zone: seg >= 180,
                rain_sample_points: vec![[2.05, 112.85, 1.0]],
                rain_cell_weights: vec![[2.05, 112.85, 1.0]],
                gauges: vec![],
                travel_window_h: None,
            });
        }
        let graph = arus_hydraulics::BasinFlowGraph {
            schema_version: "basin-flow-graph.v3".into(),
            generated_utc: "2026-12-31T00:00:00Z".into(),
            graph_revision: None,
            terrain_revision: None,
            atlas_revision: None,
            manifest_sha256: None,
            legacy_compat: true,
            dem_source: "synthetic".into(),
            dem_resolution_m: 30,
            coverage_bbox: arus_hydraulics::CoverageBbox {
                south: 1.9,
                west: 112.7,
                north: 2.5,
                east: 113.0,
            },
            tile_deg: 0.05,
            basins: vec![arus_hydraulics::BasinFlowBasin {
                basin_id: "b_main".into(),
                name: "Alpha Basin".into(),
                outlet_lat: 2.15,
                outlet_lon: 112.85,
                area_km2: 2500.0,
                bbox: [112.7, 1.9, 113.0, 2.5],
            }],
            reaches,
            tile_index: std::collections::BTreeMap::new(),
        };
        std::fs::write(
            ctx_dir.join("basin-flow-graph.v3.json"),
            serde_json::to_string(&graph).map_err(|e| e.to_string())?,
        )
        .map_err(|e| e.to_string())?;

        // Cold load + first trace.
        let t_cold = std::time::Instant::now();
        let first = run_tool(
            &state,
            "trace_downstream",
            json!({ "lat": 2.01, "lon": 112.8508, "max_nodes": 40 }),
        )?;
        let cold_ms = t_cold.elapsed().as_secs_f64() * 1000.0;
        let resp_bytes = serde_json::to_vec(&first).map_err(|e| e.to_string())?.len();
        assert_eq!(first["status"], "ok");
        assert!(first["snap"]["chainage_m"].as_f64().is_some());
        assert!(first["snap"]["distance_to_outlet_km"].as_f64().is_some());
        assert!(first["snap"]["bank_side"].is_string());

        // Warm latency (50 iterations).
        let mut warm_ms = Vec::with_capacity(50);
        for _ in 0..50 {
            let t0 = std::time::Instant::now();
            let r = run_tool(
                &state,
                "trace_downstream",
                json!({ "lat": 2.01, "lon": 112.8508, "max_nodes": 40 }),
            )?;
            let _ = serde_json::to_vec(&r).map_err(|e| e.to_string())?;
            warm_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
        }
        warm_ms.sort_by(f64::total_cmp);
        let p50 = warm_ms[25];
        let p95 = warm_ms[47];
        let p99 = warm_ms[49];

        // 4-thread concurrent smoke.
        let shared = std::sync::Arc::new(state);
        let handles: Vec<_> = (0..4)
            .map(|_| {
                let s = std::sync::Arc::clone(&shared);
                std::thread::spawn(move || {
                    for _ in 0..10 {
                        let r = run_tool(
                            &s,
                            "trace_downstream",
                            json!({ "lat": 2.01, "lon": 112.8508, "max_nodes": 40 }),
                        )
                        .expect("concurrent trace");
                        assert_eq!(r["status"], "ok");
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().expect("thread join");
        }
        println!(
            "e2e_trace_bench cold_ms={cold_ms:.3} p50_ms={p50:.3} p95_ms={p95:.3} p99_ms={p99:.3} resp_bytes={resp_bytes}"
        );
        Ok(())
    }

    #[test]
    fn mcp_trace_downstream_max_nodes_invariant_distances() -> Result<(), String> {
        let (_tmp, state) = build_fixture_state()?;
        let ctx_dir = state.context_dir.as_deref().unwrap();
        let mut reaches = Vec::with_capacity(200);
        for seg in 0..200usize {
            reaches.push(arus_hydraulics::BasinFlowReach {
                reach_id: format!("atlas:3009#{seg}"),
                basin_id: "b_main".into(),
                subbasin_id: None,
                name: "Alpha Mainstem".into(),
                strahler_order: 5,
                downstream_reach_id: if seg + 1 < 200 {
                    Some(format!("atlas:3009#{}", seg + 1))
                } else {
                    None
                },
                terminal_kind: if seg + 1 == 200 {
                    Some(arus_hydraulics::TerminalKind::OceanOutlet)
                } else {
                    None
                },
                terminal_confidence: if seg + 1 == 200 {
                    Some("verified".into())
                } else {
                    None
                },
                graph_terminal: None,
                drainage_destination: None,
                hydraulic_boundary: None,
                terminal_evidence: None,
                ownership_status: None,
                ownership_method: None,
                terrain_resolution_m: None,
                confluence_lat: None,
                confluence_lon: None,
                confluence_label: None,
                dem_d8_distance_km: 1.0,
                chainage_start_m: Some((seg as f64) * 1000.0),
                chainage_end_m: Some(((seg + 1) as f64) * 1000.0),
                head_elev_m: 200.0 - seg as f64,
                tail_elev_m: 199.0 - seg as f64,
                mean_slope: 0.001,
                local_area_km2: 5.0,
                upstream_area_km2: 5.0 * (seg as f64 + 1.0),
                catchment_area_source: Some("fabdem_d8_terrain_ownership".into()),
                regulated_by_dam: false,
                tidal_backwater_zone: seg >= 190,
                rain_sample_points: vec![[2.01, 112.85, 1.0]],
                rain_cell_weights: vec![],
                gauges: vec![],
                travel_window_h: None,
            });
        }
        let mut tile_index = std::collections::BTreeMap::new();
        tile_index.insert(
            "40_2257".to_owned(),
            vec![arus_hydraulics::TileReachEntry {
                reach_id: "atlas:3009#0".into(),
                basin_id: "b_main".into(),
                rep_lat: 2.01,
                rep_lon: 112.85,
                divide_distance_km: None,
                alt_reach_id: None,
                alt_basin_id: None,
            }],
        );
        let graph = arus_hydraulics::BasinFlowGraph {
            schema_version: "basin-flow-graph.v3".into(),
            generated_utc: "2026-12-31T00:00:00Z".into(),
            graph_revision: None,
            terrain_revision: None,
            atlas_revision: None,
            manifest_sha256: None,
            legacy_compat: true,
            dem_source: "synthetic".into(),
            dem_resolution_m: 30,
            coverage_bbox: arus_hydraulics::CoverageBbox {
                south: 1.9,
                west: 112.7,
                north: 2.5,
                east: 113.0,
            },
            tile_deg: 0.05,
            basins: vec![arus_hydraulics::BasinFlowBasin {
                basin_id: "b_main".into(),
                name: "Alpha Basin".into(),
                outlet_lat: 2.3,
                outlet_lon: 112.85,
                area_km2: 1000.0,
                bbox: [112.7, 1.9, 113.0, 2.5],
            }],
            reaches,
            tile_index,
        };
        std::fs::write(
            ctx_dir.join("basin-flow-graph.v3.json"),
            serde_json::to_string(&graph).map_err(|e| e.to_string())?,
        )
        .map_err(|e| e.to_string())?;

        let mut expected_term = None;
        let mut expected_ocean = None;
        let mut expected_junc = None;
        for mn in [1u64, 2, 5, 10, 25, 40] {
            let r = run_tool(
                &state,
                "trace_downstream",
                json!({ "lat": 2.01, "lon": 112.85, "max_nodes": mn }),
            )?;
            let dt = r["snap"]["distance_to_terminal_km"].as_f64();
            let do_ = r["snap"]["distance_to_ocean_km"].as_f64();
            let dj = r["snap"]["distance_to_next_junction_km"].as_f64();
            assert_eq!(dt, Some(200.0), "max_nodes={mn}");
            assert_eq!(do_, Some(200.0), "max_nodes={mn}");
            assert_eq!(dj, None, "no artificial segment junctions at max_nodes={mn}");
            if expected_term.is_none() {
                expected_term = dt;
                expected_ocean = do_;
                expected_junc = dj;
            } else {
                assert_eq!(dt, expected_term);
                assert_eq!(do_, expected_ocean);
                assert_eq!(dj, expected_junc);
            }
        }
        Ok(())
    }

    #[test]
    fn mcp_trace_downstream_hillside_storm_csr_exact_20mm() -> Result<(), String> {
        let (_tmp, state) = build_fixture_state()?;
        let ctx_dir = state.context_dir.as_deref().unwrap();

        // 2x2 regional radar frame: pixel (0,0) hillside = 80 mm/hr, others (incl. channel) = 0.
        let rdir = ctx_dir.join("radar-2km");
        std::fs::create_dir_all(&rdir).map_err(|e| e.to_string())?;
        let now_str = format_utc_rfc3339(now_epoch_secs());
        let rmeta = json!({
            "bounds": [112.0, 1.0, 113.0, 2.0],
            "max_mm_hr": 80.0 / 3.0,
            "issued_utc": now_str,
            "steps_min": [-180, -120, -60]
        });
        std::fs::write(
            rdir.join("meta.json"),
            serde_json::to_string(&rmeta).map_err(|e| e.to_string())?,
        )
        .map_err(|e| e.to_string())?;

        // Write 2x2 RGBA PNG with pixel 0 red=255 (80 mm/hr), pixels 1,2,3 red=0.
        let write_2x2_png = |path: &std::path::Path| -> Result<(), String> {
            let f = std::fs::File::create(path).map_err(|e| e.to_string())?;
            let mut enc = png::Encoder::new(f, 2, 2);
            enc.set_color(png::ColorType::Rgba);
            enc.set_depth(png::BitDepth::Eight);
            let mut writer = enc.write_header().map_err(|e| e.to_string())?;
            let data = [
                255u8, 0, 0, 255, // (0,0) hillside storm = 80 mm/hr
                0, 0, 0, 255, // (0,1)
                0, 0, 0, 255, // (1,0)
                0, 0, 0, 255, // (1,1) river channel = 0 mm/hr
            ];
            writer.write_image_data(&data).map_err(|e| e.to_string())
        };
        for sm in [-180, -120, -60] {
            write_2x2_png(&rdir.join(format!("step_{sm}.png")))?;
        }

        // Write CSR weights: hillside cell 0 is 25%, river channel cell 3 is 75%.
        let csr = json!({
            "schema_version": "arus.catchment_rain_csr.v1",
            "atlas_revision": "test",
            "legacy_compat": true,
            "grids": {
                "radar_2x2": {
                    "grid_id": "radar_2x2",
                    "cols": 2,
                    "rows": 2,
                    "bounds_wgs84": [112.0, 1.0, 113.0, 2.0],
                    "row_order": "north_to_south",
                    "reach_ids": ["atlas:1"],
                    "row_offsets": [0, 2],
                    "weather_cell_ids": [0, 3],
                    "intersection_area_m2": [250_000.0, 750_000.0],
                    "catchment_area_m2": [1_000_000.0]
                }
            }
        });
        std::fs::write(
            ctx_dir.join("catchment-rain-weights.csr.json"),
            serde_json::to_string(&csr).map_err(|e| e.to_string())?,
        )
        .map_err(|e| e.to_string())?;

        let mut tile_index = std::collections::BTreeMap::new();
        tile_index.insert(
            "25_2255".to_owned(),
            vec![arus_hydraulics::TileReachEntry {
                reach_id: "atlas:1".into(),
                basin_id: "b1".into(),
                rep_lat: 1.25,
                rep_lon: 112.75,
                divide_distance_km: None,
                alt_reach_id: None,
                alt_basin_id: None,
            }],
        );
        let graph = arus_hydraulics::BasinFlowGraph {
            schema_version: "basin-flow-graph.v3".into(),
            generated_utc: "2026-12-31T00:00:00Z".into(),
            graph_revision: None,
            terrain_revision: None,
            atlas_revision: None,
            manifest_sha256: None,
            legacy_compat: true,
            dem_source: "synthetic".into(),
            dem_resolution_m: 30,
            coverage_bbox: arus_hydraulics::CoverageBbox {
                south: 1.0,
                west: 112.0,
                north: 2.0,
                east: 113.0,
            },
            tile_deg: 0.05,
            basins: vec![arus_hydraulics::BasinFlowBasin {
                basin_id: "b1".into(),
                name: "Alpha Basin".into(),
                outlet_lat: 1.25,
                outlet_lon: 112.75,
                area_km2: 1.0,
                bbox: [112.0, 1.0, 113.0, 2.0],
            }],
            reaches: vec![arus_hydraulics::BasinFlowReach {
                reach_id: "atlas:1".into(),
                basin_id: "b1".into(),
                subbasin_id: None,
                name: "Alpha Reach".into(),
                strahler_order: 2,
                downstream_reach_id: None,
                terminal_kind: Some(arus_hydraulics::TerminalKind::OceanOutlet),
                terminal_confidence: None,
                graph_terminal: None,
                drainage_destination: None,
                hydraulic_boundary: None,
                terminal_evidence: None,
                ownership_status: None,
                ownership_method: None,
                terrain_resolution_m: None,
                confluence_lat: None,
                confluence_lon: None,
                confluence_label: None,
                dem_d8_distance_km: 1.0,
                chainage_start_m: Some(0.0),
                chainage_end_m: Some(1000.0),
                head_elev_m: 10.0,
                tail_elev_m: 0.5,
                mean_slope: 0.01,
                local_area_km2: 1.0,
                upstream_area_km2: 1.0,
                catchment_area_source: Some("fabdem_d8_terrain_ownership".into()),
                regulated_by_dam: false,
                tidal_backwater_zone: true,
                rain_sample_points: vec![[1.25, 112.75, 1.0]],
                rain_cell_weights: vec![],
                gauges: vec![],
                travel_window_h: None,
            }],
            tile_index,
        };
        std::fs::write(
            ctx_dir.join("basin-flow-graph.v3.json"),
            serde_json::to_string(&graph).map_err(|e| e.to_string())?,
        )
        .map_err(|e| e.to_string())?;

        let r = run_tool(
            &state,
            "trace_downstream",
            json!({ "lat": 1.25, "lon": 112.75, "include_upstream_rain": true }),
        )?;
        assert_eq!(r["status"], "ok");
        assert_eq!(r["upstream_rain"]["aggregation_method"], "csr_area_weighted_v1");
        assert_eq!(r["upstream_rain"]["rainfall_method"], "csr_area_weighted_v1");
        assert_eq!(r["upstream_rain"]["fallback_used"], false);
        assert_eq!(r["upstream_rain"]["weather_grid"], "radar_2x2");
        assert_eq!(r["upstream_rain"]["past_3h_mean_mm"], 20.0);
        assert_eq!(r["upstream_rain"]["past_3h_max_mm"], 80.0);
        assert_eq!(r["upstream_rain"]["mapped_reach_fraction"], 1.0);
        assert_eq!(r["upstream_rain"]["mapped_area_fraction"], 1.0);
        assert_eq!(r["upstream_rain"]["weather_valid_area_fraction"], 1.0);
        Ok(())
    }
}
