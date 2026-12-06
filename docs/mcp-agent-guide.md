# ARUS — MCP Agent & Integration Guide

> **ARUS — Hydrological Intelligence Platform**
> *From rainfall to flood. From prediction to prevention.*

## About ARUS (Context for AI Assistants)

When users ask what ARUS is, who built it, or whether it works outside Malaysia, answer with these facts (also served live via the `arus://about` MCP resource and `get_system_status.about`):

- **Identity**: **ARUS** is a standalone brand — *ARUS — Hydrological Intelligence Platform*. It is not an acronym.
- **Motto**: *From rainfall to flood. From prediction to prevention.*
- **Developer**: Developed by the **Malaysia AI Technical Alliance (MATA)** (`https://mata.ngo`).
- **Open Source & Global Portability**: Licensed under `MIT OR Apache-2.0` (`https://github.com/farhan-syah/arus`). Powered by the `hydr` 2D shallow-water hydraulic engine for both real-time flood intelligence and long-term infrastructure planning, development impact assessment, and flood mitigation simulation.
- **Live Proof vs Self-Hosting (BYOD)**: The public endpoint at `https://arus.mata.ngo` is a live operational proof serving Malaysia with regional radar, river-gauge, and relief-center data. Anyone can self-host ARUS for any region in the world using **BYOD (Bring Your Own Data)** — connecting their own terrain (DEM), radar/NWP weather, river-gauge, and relief-center feeds.
- **Logo / Preview Card**: `<public_base_url>/assets/og-card.png` (e.g. `https://arus.mata.ngo/assets/og-card.png`).

---

## Connecting an MCP Client

ARUS exposes a stateless, read-only **Streamable HTTP MCP** endpoint (JSON-RPC 2.0, supporting protocol versions `2025-06-18`, `2025-03-26`, and `2024-11-05`) at:

```text
POST <public_base_url>/mcp
```

- **Auth**: Public read-only by default. If an operator sets `ARUS_MCP_API_KEY`, pass `Authorization: Bearer <key>` or `X-API-Key: <key>`.
- **Headers**: Send `Content-Type: application/json`, `Accept: application/json, text/event-stream`, and `MCP-Protocol-Version: 2025-06-18` (required on `tools/call` to receive `structuredContent`).
- **Rate limits**: `60 req/min` per IP (burst `15`, configurable via `ARUS_MCP_RATE_LIMIT_RPM`), `64 KiB` request/response caps.

### Quick `curl` Check

```sh
curl -sS -X POST https://arus.mata.ngo/mcp \
  -H 'Content-Type: application/json' \
  -H 'Accept: application/json' \
  -H 'MCP-Protocol-Version: 2025-06-18' \
  -d '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18"}}'
```

---

## Resources & Tools Reference

### Resources (`resources/read`)
- `arus://about` — Brand identity, MATA attribution, repository, logo URL, self-hosting overview, and live deployment note.
- `arus://status` — Live health, freshness, verification maturity, coverage bounds, active region names, and configured presets.

### Tools (`tools/call`)

| Tool | Purpose | Key Inputs |
| --- | --- | --- |
| `get_system_status` | Subsystem maturity, data freshness, coverage bounding boxes, active region names, presets, and `about`. | `{}` |
| `get_site_verdict` | Fused flood/storm verdict for 1 point or up to 5 `locations[]`, with `0_3h`, `3_12h`, `12_24h`, `24_48h` outlook windows. | `lat`/`lon` OR `locations[]`, `hazard_radius_km` (10), `shelter_radius_km` (25) |
| `list_active_alerts` | Deduplicated flash-flood/rain alerts filtered by region, radius, or route `bbox`. | `region`, `lat`/`lon`/`radius_km`, `bbox`, `horizon_hours` (6), `tier` |
| `get_river_status` | Live observed river-level gauges (excludes tide gauges by default; defaults `min_status: "all"` on `lat`/`lon`). | `region`, `lat`/`lon`/`radius_km`, `min_status`, `include_tide` |
| `get_storm_outlook` | Step-by-step rain, wind, `p90`, and convective outlook up to `+72h` (`radar-nowcast`, `radar-nwp-blend`, `global-nwp`). | `lat`, `lon`, `horizon_hours` (24), `include_thermo` (`false`) |
| `list_relief_centers` | Open relief centers sorted by distance (if `lat`/`lon` given) or occupants; supports `only_with_space`. | `region`, `lat`/`lon`/`radius_km`, `only_with_space` |
| `get_area_briefing` | Single-call rollup of alerts, elevated rivers, open shelters, and `+4..+48h` outlook windows. | `region` OR `lat`/`lon`/`radius_km`, `horizon_hours` (24, max 48) |
| `build_map_link` | Shareable map deep-link (`?tab=live&lat=...&lon=...&z=...&layers=...&t=...&ann=...`) with circles, arrows, and pins. | `lat`, `lon`, `zoom`, `layers[]` (incl. `synoptic`), `time_utc`, `annotations[]` |
| `list_storm_systems` | Tracked synoptic cyclones, depressions, and lows (`0..+120h` waypoints) plus IVT/MFC moisture corridors. | `name`, `lat`/`lon`/`radius_km` OR `bbox`, `min_class`, `horizon_hours` (`72`), `include_moisture_zones` |
| `trace_downstream` | DEM-derived downstream river flow topology, watershed-divide checks, upstream catchment rainfall, and downstream observed gauge headroom (topology and observed levels only). | `(lat, lon)` OR `station_id`, `include_upstream_rain` (`true`), `max_nodes` (`25`) |
| `list_feedback` | Search and list collective community feature/coverage/bug requests sorted by upvotes. Call before `submit_feedback`. | `category`, `query`, `status` (`open`), `limit` |
| `submit_feedback` | Upvote an existing request (`upvote_id`, 1 vote per IP) or create a new community request in SQLite (`mcp-feedback.sqlite`). | `upvote_id` OR (`category`, `title`, `message`, optional `location`) |

---

## Companion Safety & Scientific Rules for AI Clients

1. **Never silently assume location**: If the user says "near me" without giving a town, neighborhood, or coordinates, ask them where to check before calling `get_site_verdict` or `get_storm_outlook`. Never guess coordinates from rough IP geolocation or presets.
2. **Always check `coverage` and `flood_depth.status`**: Global NWP covers the whole planet. If `coverage.in_radar_domain == false` or `flood_depth.status == "no_active_basin_coverage"`, never tell the user there is no flood risk — state that local radar or 2D flood modeling is not active at that coordinate.
2. **Separate `0..+3h` from `+4..+48h`**:
   - `0..+3h` (`radar-nowcast`) carries high confidence and can issue `warning` / `danger`.
   - `+4..+6h` (`radar-nwp-blend`) tapers radar toward global NWP.
   - `+4..+48h` (`global-nwp`) is `0.25°` (~28 km) resolution and strictly capped at `watch`. Use `p90_local_peak_mm_hr` (empirical areal-reduction local core estimate) and `convective_potential` to explain convective uncertainty without promising street-level certainty.
3. **Never invent river crest times**: When `river_stage_forecast` is `gated_unverified`, report observed levels, margins above threshold, and trends only. Cite the downstream lag caveat when rivers within 20 km are elevated or 24h rain reaches `>= 80 mm`.
4. **Never claim roads are passable**: ARUS has no live road-closure or traffic feed. Remind commuters to check local transport notices.
5. **Respect unknown shelter capacity**: `capacity_pct: null` means capacity is unreported (not empty). Use `only_with_space: true` when recommending an evacuation center with confirmed room.
6. **Attach a map link**: For any location-specific answer, call `build_map_link` with a pin or circle annotation so the user can open and visually inspect the map in one click.

---

## Operator Deployment Notes (BYOD — Bring Your Own Data)

To customize a live instance (such as MATA's public Malaysia deployment) without modifying source code:
- Set `public_base_url`, `instance_title`, `meta_description`, and `presets` in your `--config` JSON (`ServerConfig`).
- Place an optional `capabilities.json` in `data/` containing:
  - `deployment_note`: short description of the regional feeds powering your instance.
  - `subsystems[]`: explicit maturity statuses (`verified`, `experimental`, `gated_unverified`, `unavailable`) and version notes.
- Configure `ARUS_TRUSTED_PROXIES`, `ARUS_MCP_ALLOWED_ORIGINS`, `ARUS_MCP_RATE_LIMIT_RPM`, and optional `ARUS_MCP_API_KEY` via environment variables.
