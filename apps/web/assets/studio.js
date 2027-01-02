// ARUS 2026 Flood Simulation Studio Client
// Driven by real hydr 0.1.0 binary Float32 frames (/api/v1/runs/{id}/grid & frames.bin).

import { createEventBus } from './studio/core/events.js';
import { createSelectionStore } from './studio/core/selection.js';
import { createCapabilitiesStore } from './studio/core/capabilities.js';
import { createHistoryStack } from './studio/core/history.js';
import {
  createSlotManager,
  computeAdverseImpactSummary,
  FIDELITY_PRESETS,
  resolveFidelityPreset,
} from './studio/state/slots.js';
import { createWebGLFloodRenderer } from './studio/render/webgl-flood.js';

const studioBus = createEventBus();
const studioCapabilities = createCapabilitiesStore();
const studioSelection = createSelectionStore(studioBus);
const studioHistory = createHistoryStack({ maxDepth: 50 });
const studioSlots = createSlotManager(studioBus, studioCapabilities);
const webglFlood = createWebGLFloodRenderer({ id: 'arus-webgl-flood' });

// Resolve API and asset URLs relative to the mounted Studio directory (works at / and /arus/).
const APP_BASE = new URL('.', window.location.href).href.replace(/\/$/, '');
const apiUrl = (path) => `${APP_BASE}/${String(path).replace(/^\/+/, '')}`;

let SERVER_PRESETS = [
  { id: 'default', name: 'Kuala Lumpur, Malaysia', lon: 101.696, lat: 3.149, zoom: 10.2, pitch: 0, bearing: 0, isServer: true },
];
let PRESETS = [...SERVER_PRESETS];

const state = {
  basemap: 'topo', // topo | sat | dark
  center: { lon: 109.2, lat: 4.15 },
  initZoom: 5.5,
  initPitch: 0,
  initBearing: 0,
  fixedView: false,
  tool: 'inspect', // inspect | pick | bund | pond | xsection
  layer: 'depth',  // depth | velocity | hazard | diff
  envelopeMode: false,
  particlesOn: true,
  is3D: true,
  playing: false,
  speed: 1,
  frameIdx: 0,
  lastTickMs: 0,
  runId: null,
  grid: null,
  frames: [],
  diffData: null,
  interventions: [],
  interventionStrokes: [],
  baselineInterventions: [],
  lastBundCell: null,
  activeStormStops: null,
  xsecPts: [],
  selectedCell: null,
  uploadedDem: null,
  cachedDem: null,
  nwpPeakMmHr: null,
  startEpochMs: Date.now(),
  tzLabel: 'UTC',
  spanHours: 0,
  antecedentMm: 0,
  hourlyRainMm: [],
  spatialRainGrid: null,
  hourlyTideM: [],
  drainageMmHr: 0,
  evapMmDay: 0,
  observedGauges: [],
  boundaryGeoJson: null,
  boundaryGrid: null,
  boundaryCellMask: null,
  outlookHotspots: [],
  particles: [],
  profile: 'researcher', // public | researcher
  serverConfig: null,
  serverContext: null,
  directorOutlookSet: false,
  pickingStressSite: false,
  stressSite: null,
  pinnedProbes: [],
  activeAbort: null,
  lastCompareMode: false,
  verdictTarget: null,
  activeEngine: 'Server · F64',
  simWorker: null,
  simWorkerSeq: 0,
  wasmAvailable: true,
  staticVectorsDirty: true,
  frameRasterCache: new Map(),
  displayPrefs: {
    showFlood: true,
    showRivers: true,
    showBoundary: true,
    showMarkers: true,
    showParticles: true,
    is3D: true,
    showLabels: true,
    basemap: 'topo',
    layer: 'depth',
    depthCutoffM: 0.08,
    floodOpacity: 0.95,
    riverOpacity: 0.72,
    units: 'metric', // metric | imperial
    clock: '12h',    // 12h | 24h
    timezone: 'local', // 'local' (browser locale) or IANA zone (e.g. 'UTC', 'Asia/Kuala_Lumpur')
    showMetrics: true,
    showLegend: true,
  },
  simConfig: {
    mode: 'forecast', // forecast | stress | physics
    horizon: '5d',    // 5d | 15d | mjo
    rainMult: 1.0,
    stressMmDay: 150,
    stressDays: 3,
    stressPadM: 0,
    rainfallMmHr: 280,
    durationS: 360,
    hyetograph: 'peak-storm',
    soil: 'impervious',
    boundary: 'transmissive',
    manningN: 0.035,
    windX: 0,
    startDry: false,
    enableEvap: true,
    enableDrain: true,
    stormDrainScore: 0.5,
    urbanDrainMmHr: 0,
    stormStops: [],
    initialStateSource: 'dry', // dry | user-specified | operational-checkpoint | historical-checkpoint | reconstructed
    drainageSchedule: [],
    windSchedule: [],
    tideMode: 'live', // live | spring-high | off
    compute: 'auto', // auto | server
    fidelityPreset: 'balanced', // rapid | balanced | detailed
  },
  studio: {
    bus: studioBus,
    capabilities: studioCapabilities,
    selection: studioSelection,
    history: studioHistory,
    slots: studioSlots,
    webglFlood,
  },
  stormDrainGrid: null,
  liveInterventions: [],
  liveBasinId: null,
  liveOverlays: new Map(),
  serverAlertPlaces: new Map(),
  catalogBoundaries: [],
  hoveredBoundary: null,
  activeBoundaryName: null,
  lastFramesBuf: null,
  userOverrideCutoff: false,
};

function fmtDepth(m, decimals = 2) {
  if (!Number.isFinite(m)) return '—';
  if (state.displayPrefs.units === 'imperial') {
    return `${(m * 3.28084).toFixed(decimals)} ft`;
  }
  return `${m.toFixed(decimals)} m`;
}

function fmtArea(km2, decimals = 1) {
  if (!Number.isFinite(km2)) return '—';
  if (state.displayPrefs.units === 'imperial') {
    return `${(km2 * 0.386102).toFixed(decimals)} mi²`;
  }
  return `${km2.toFixed(decimals)} km²`;
}

function fmtSpeed(ms, decimals = 2) {
  if (!Number.isFinite(ms)) return '—';
  if (state.displayPrefs.units === 'imperial') {
    return `${(ms * 3.28084).toFixed(decimals)} ft/s`;
  }
  return `${ms.toFixed(decimals)} m/s`;
}

function fmtRain(mmHr, decimals = 1) {
  if (!Number.isFinite(mmHr)) return '—';
  if (state.displayPrefs.units === 'imperial') {
    return `${(mmHr / 25.4).toFixed(decimals)} in/hr`;
  }
  return `${mmHr.toFixed(decimals)} mm/hr`;
}

const TZ_FRIENDLY_SHORT = {
  'Asia/Kuala_Lumpur': 'MYT',
  'Asia/Singapore': 'SGT',
  'Asia/Jakarta': 'WIB',
  'Asia/Bangkok': 'ICT',
  'Asia/Manila': 'PHT',
  'Asia/Tokyo': 'JST',
  'Asia/Kolkata': 'IST',
  'UTC': 'UTC',
};

function getBrowserTimeZone() {
  try {
    return Intl.DateTimeFormat().resolvedOptions().timeZone || 'UTC';
  } catch (_) {
    return 'UTC';
  }
}

function getActiveTimeZone() {
  const pref = state.displayPrefs.timezone;
  if (pref && pref !== 'local') return pref;
  return getBrowserTimeZone();
}

const tzFmtCache = new Map();
function getTzFormatter(tz) {
  let fmt = tzFmtCache.get(tz);
  if (fmt) return fmt;
  try {
    fmt = new Intl.DateTimeFormat('en-US', {
      timeZone: tz,
      year: 'numeric',
      month: '2-digit',
      day: '2-digit',
      weekday: 'short',
      hour: '2-digit',
      minute: '2-digit',
      second: '2-digit',
      hourCycle: 'h23',
      timeZoneName: 'short',
    });
  } catch (_) {
    fmt = tzFmtCache.get('UTC') || new Intl.DateTimeFormat('en-US', {
      timeZone: 'UTC',
      year: 'numeric',
      month: '2-digit',
      day: '2-digit',
      weekday: 'short',
      hour: '2-digit',
      minute: '2-digit',
      second: '2-digit',
      hourCycle: 'h23',
      timeZoneName: 'short',
    });
  }
  tzFmtCache.set(tz, fmt);
  return fmt;
}

function getTimePartsInTz(epochMs, tzOverride) {
  const tz = tzOverride || getActiveTimeZone();
  const d = new Date(epochMs);
  const parts = getTzFormatter(tz).formatToParts(d);
  const mapParts = {};
  for (const p of parts) mapParts[p.type] = p.value;
  const h24 = parseInt(mapParts.hour, 10) % 24;
  const mi = parseInt(mapParts.minute, 10) || 0;
  const sec = parseInt(mapParts.second, 10) || 0;
  const tzShort = TZ_FRIENDLY_SHORT[tz] || mapParts.timeZoneName || 'UTC';
  return {
    year: mapParts.year,
    month: mapParts.month,
    dayNum: parseInt(mapParts.day, 10) || 1,
    day: mapParts.day,
    weekday: mapParts.weekday,
    h24,
    mi,
    sec,
    dayKey: `${mapParts.year}-${mapParts.month}-${mapParts.day}`,
    tzShort,
    tz,
  };
}

function fmtClockTime(epochMs, tzLabel) {
  const p = getTimePartsInTz(epochMs);
  const label = tzLabel || p.tzShort;
  const mm = String(p.mi).padStart(2, '0');
  if (state.displayPrefs.clock === '24h') {
    return `${p.weekday} ${p.dayNum} · ${String(p.h24).padStart(2, '0')}:${mm} ${label}`;
  }
  const ap = p.h24 >= 12 ? 'PM' : 'AM';
  const h12 = p.h24 % 12 === 0 ? 12 : p.h24 % 12;
  return `${p.weekday} ${p.dayNum} · ${h12}:${mm} ${ap} ${label}`;
}

// High-resolution offscreen water raster canvas pushed via MapLibre ImageSource
const rasterCanvas = document.createElement('canvas');
rasterCanvas.width = 384;
rasterCanvas.height = 384;
const rasterCtx = rasterCanvas.getContext('2d');
let lastRasterKey = '';

function ensureRasterCanvasSize(cols, rows) {
  const rSize = Math.min(512, Math.max(384, cols || 384, rows || 384));
  if (rasterCanvas.width !== rSize || rasterCanvas.height !== rSize) {
    rasterCanvas.width = rSize;
    rasterCanvas.height = rSize;
  }
  return rSize;
}

function resolveLiveBasinResolution(grid) {
  const rawDx = Number(grid?.metadata?.dx_m);
  const dxM = Number.isFinite(rawDx) && rawDx > 0 ? rawDx : 500;
  const tier = (typeof grid?.tier === 'string' && grid.tier)
    ? grid.tier
    : (dxM <= 100 ? 'urban-2d' : 'regional');
  return { dx_m: dxM, tier };
}

function isPointCoveredByFinerLiveBasin(lon, lat, selfDxM) {
  if (!Number.isFinite(selfDxM) || selfDxM <= 0) return false;
  for (const ov of state.liveOverlays.values()) {
    const m = ov.grid?.metadata;
    if (!m || !Array.isArray(m.wgs84_bounds) || m.wgs84_bounds.length !== 4) continue;
    const ovDx = Number.isFinite(ov.dx_m) ? ov.dx_m : Number(m.dx_m);
    if (!Number.isFinite(ovDx) || ovDx >= selfDxM) continue;
    const isFiner = (ov.tier === 'urban-2d' && selfDxM > 100) || (ovDx < selfDxM * 0.5);
    if (!isFiner) continue;
    const [minLon, minLat, maxLon, maxLat] = m.wgs84_bounds;
    if (lon >= minLon && lon <= maxLon && lat >= minLat && lat <= maxLat) {
      return true;
    }
  }
  return false;
}

let map = null;
let layersReady = false;
let initialSimTriggered = false;

function $(id) { return document.getElementById(id); }

function getBasemapStyle(mode) {
  if (mode === 'dark') return 'https://tiles.openfreemap.org/styles/dark';
  if (mode === 'sat') {
    return {
      version: 8,
      sources: {
        esriSat: {
          type: 'raster',
          tiles: ['https://server.arcgisonline.com/ArcGIS/rest/services/World_Imagery/MapServer/tile/{z}/{y}/{x}'],
          tileSize: 256,
          maxzoom: 18,
        },
        esriLabels: {
          type: 'raster',
          tiles: ['https://services.arcgisonline.com/ArcGIS/rest/services/Reference/World_Boundaries_and_Places/MapServer/tile/{z}/{y}/{x}'],
          tileSize: 256,
          maxzoom: 18,
        },
      },
      layers: [
        { id: 'sat-imagery', type: 'raster', source: 'esriSat' },
        { id: 'sat-labels', type: 'raster', source: 'esriLabels', paint: { 'raster-opacity': 0.9 } },
      ],
    };
  }
  return 'https://tiles.openfreemap.org/styles/positron';
}

function buildOfflineStyle() {
  return {
    version: 8,
    sources: {},
    layers: [{ id: 'bg', type: 'background', paint: { 'background-color': '#e2e8f0' } }],
  };
}

function findFirstLabelLayerId() {
  if (!map) return undefined;
  const style = map.getStyle();
  if (!style || !style.layers) return undefined;
  if (state.basemap === 'sat') return 'sat-labels';
  const sym = style.layers.find((l) => l.type === 'symbol');
  return sym ? sym.id : undefined;
}

function findFloodInsertBeforeId() {
  if (!map) return undefined;
  const style = map.getStyle();
  if (!style || !style.layers) return undefined;
  if (state.basemap === 'sat') return 'sat-labels';
  // Place flood water beneath vector buildings, roads, highways, and labels
  // so street geometry and structures stay crisp when zoomed in (< 300 m).
  const struct = style.layers.find((l) =>
    !l.id.startsWith('arus-')
    && /^(building|tunnel|road|highway|bridge|railway|aeroway)/i.test(l.id),
  );
  if (struct) return struct.id;
  return findFirstLabelLayerId();
}

function floodOpacityExpr(base) {
  const hi = Math.max(0.1, Math.min(1.0, Number.isFinite(base) ? base : 0.95));
  const lo = Math.min(hi, Math.max(0.45, hi * 0.58));
  return ['interpolate', ['linear'], ['zoom'], 11, hi, 13.5, lo];
}

function pushpinSvg(headColor = '#ef4444', w = 26, h = 38) {
  return `<svg width="${w}" height="${h}" viewBox="0 0 28 42" xmlns="http://www.w3.org/2000/svg" aria-hidden="true">`
    + '<polygon points="12.6,18 15.4,18 14.6,37 14,41.5 13.4,37" fill="#64748b"/>'
    + '<polygon points="13.2,18 14.3,18 14.0,39 13.6,37" fill="#94a3b8"/>'
    + `<circle cx="14" cy="11" r="9.5" fill="${headColor}"/>`
    + '<circle cx="11.2" cy="7.6" r="2.3" fill="#ffffff" opacity="0.92"/>'
    + '<circle cx="8.6" cy="11.2" r="1.15" fill="#ffffff" opacity="0.88"/>'
    + '</svg>';
}

function setPinDropMode(on) {
  state.pinDropMode = Boolean(on);
  document.body.classList.toggle('pin-drop-mode', state.pinDropMode);
  const btn = document.querySelector('.arus-pin-ctrl-btn');
  if (btn) btn.classList.toggle('active', state.pinDropMode);
}

function initMap() {
  const rawDpr = window.devicePixelRatio || 1;
  map = new maplibregl.Map({
    container: 'map',
    style: getBasemapStyle(state.basemap),
    center: [state.center.lon, state.center.lat],
    zoom: Math.min(state.initZoom, state.profile === 'public' ? 15.5 : 17.5),
    minZoom: 1.8,
    maxZoom: state.profile === 'public' ? 15.5 : 17.5,
    pitch: state.initPitch,
    bearing: state.initBearing,
    pixelRatio: Math.min(rawDpr, 2),
    antialias: rawDpr < 2,
    preserveDrawingBuffer: false,
  });

class PinDropControl {
  onAdd(mapInstance) {
    this._map = mapInstance;
    const container = document.createElement('div');
    container.className = 'maplibregl-ctrl arus-pin-ctrl';
    const btn = document.createElement('button');
    btn.type = 'button';
    btn.className = 'arus-pin-ctrl-btn';
    btn.title = 'Drag pin onto map (or click) to check water depth';
    btn.setAttribute('aria-label', 'Drag pin onto map to check water depth');
    btn.innerHTML = pushpinSvg('#ef4444', 26, 38);

    btn.addEventListener('pointerdown', (ev) => {
      if (ev.pointerType === 'mouse' && ev.button !== 0) return;
      ev.preventDefault();
      ev.stopPropagation();
      const isTouch = ev.pointerType === 'touch' || ev.pointerType === 'pen';
      const fingerOffsetY = isTouch ? 28 : 0;
      try { btn.setPointerCapture(ev.pointerId); } catch (_) {}
      const startX = ev.clientX;
      const startY = ev.clientY;
      let dragging = false;
      let ghost = null;

      const onMove = (me) => {
        const dx = me.clientX - startX;
        const dy = me.clientY - startY;
        if (!dragging && Math.hypot(dx, dy) > 5) {
          dragging = true;
          setPinDropMode(false);
          ghost = document.createElement('div');
          ghost.className = 'arus-pin-ghost';
          ghost.innerHTML = pushpinSvg('#ef4444', 30, 44);
          document.body.appendChild(ghost);
        }
        if (ghost) {
          ghost.style.left = `${me.clientX}px`;
          ghost.style.top = `${me.clientY - fingerOffsetY}px`;
        }
      };

      const cleanupDrag = () => {
        window.removeEventListener('pointermove', onMove);
        window.removeEventListener('pointerup', onUp);
        window.removeEventListener('pointercancel', cleanupDrag);
        try { btn.releasePointerCapture(ev.pointerId); } catch (_) {}
        if (ghost) {
          ghost.remove();
          ghost = null;
        }
      };

      const onUp = (ue) => {
        cleanupDrag();
        if (dragging) {
          const rect = this._map.getContainer().getBoundingClientRect();
          const dropX = ue.clientX;
          const dropY = ue.clientY - fingerOffsetY;
          if (
            dropX >= rect.left && dropX <= rect.right
            && dropY >= rect.top && dropY <= rect.bottom
          ) {
            const lngLat = this._map.unproject([dropX - rect.left, dropY - rect.top]);
            dropLivePinAt(lngLat.lng, lngLat.lat);
          }
        } else {
          setPinDropMode(!state.pinDropMode);
        }
      };

      window.addEventListener('pointermove', onMove);
      window.addEventListener('pointerup', onUp);
      window.addEventListener('pointercancel', cleanupDrag);
    });

    container.appendChild(btn);
    this._container = container;
    return container;
  }

  onRemove() {
    if (this._container && this._container.parentNode) {
      this._container.parentNode.removeChild(this._container);
    }
    this._map = null;
  }
}

class LocateMeControl {
  onAdd(mapInstance) {
    this._map = mapInstance;
    const container = document.createElement('div');
    container.className = 'maplibregl-ctrl maplibregl-ctrl-group arus-locate-ctrl';
    const btn = document.createElement('button');
    btn.type = 'button';
    btn.className = 'arus-locate-btn';
    btn.title = 'Snap to my current location';
    btn.setAttribute('aria-label', 'Snap to my current location');
    btn.innerHTML = `<svg width="18" height="18" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.1" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><circle cx="12" cy="12" r="4"/><path d="M12 2v3M12 19v3M2 12h3M19 12h3"/></svg>`;

    btn.addEventListener('click', (ev) => {
      ev.preventDefault();
      ev.stopPropagation();
      if (!navigator.geolocation) {
        if (typeof showToast === 'function') showToast('Geolocation is not supported by this browser.');
        return;
      }
      btn.classList.add('locating');
      navigator.geolocation.getCurrentPosition(
        (pos) => {
          btn.classList.remove('locating');
          const lat = pos.coords.latitude;
          const lon = pos.coords.longitude;
          if (!Number.isFinite(lat) || !Number.isFinite(lon)) return;
          const targetZoom = Math.max(this._map.getZoom(), 13.5);
          this._map.flyTo({ center: [lon, lat], zoom: targetZoom, duration: 900 });
          dropLivePinAt(lon, lat);
        },
        (err) => {
          btn.classList.remove('locating');
          const msg = err && err.code === 1
            ? 'Location permission denied. Enable location access to snap to your position.'
            : 'Unable to determine your current location.';
          if (typeof showToast === 'function') showToast(msg);
        },
        { enableHighAccuracy: true, timeout: 12000, maximumAge: 30000 },
      );
    });

    container.appendChild(btn);
    this._container = container;
    return container;
  }

  onRemove() {
    if (this._container && this._container.parentNode) {
      this._container.parentNode.removeChild(this._container);
    }
    this._map = null;
  }
}

  map.addControl(new maplibregl.ScaleControl({ maxWidth: 110, unit: 'metric' }), 'bottom-left');
  map.addControl(new PinDropControl(), 'top-right');
  map.addControl(new LocateMeControl(), 'top-right');
  map.addControl(new maplibregl.NavigationControl({ visualizePitch: true }), 'top-right');
  // Prefetch relief-center shelters immediately in parallel with basemap tile load.
  loadAndRenderShelters();
  loadAtlasHydro();

  let fellBack = false;
  map.on('error', (e) => {
    if (!fellBack && !map.isStyleLoaded() && (!e || !e.sourceId)) {
      fellBack = true;
      map.setStyle(buildOfflineStyle());
    }
  });

  map.on('style.load', () => {
    layersReady = false;
    lastRasterKey = '';
    atlasHydroState.origWaterFilters.clear();
    ensureMapLayers();
    if (atlasHydroState.available && (atlasHydroState.mode === 'pmtiles' || atlasHydroState.data)) {
      applyAtlasHydroLayers();
    }
    if (webglFlood.isSupported()) {
      const anchor = map.getLayer('arus-river-halo')
        ? 'arus-river-halo'
        : (findFloodInsertBeforeId() || (map.getLayer('arus-particles-line') ? 'arus-particles-line' : undefined));
      webglFlood.ensureAttached(map, anchor);
    }
    if (state.grid) {
      updateDomainOutline(state.grid.metadata.wgs84_bounds);
      renderFloodCanvas(true);
    }
    if (typeof overlayState !== 'undefined') {
      overlayState.synopticLastKey = '';
      if (overlayState.showSynoptic && typeof renderSynopticOverlay === 'function') {
        renderSynopticOverlay(true);
      }
    }
    if (!initialSimTriggered) {
      initialSimTriggered = true;
      loadInitialLiveOrSim();
    }
  });

  map.on('load', () => {
    if (!layersReady) ensureMapLayers();
    renderIncidentMarkers();
    loadAndRenderShelters();
    renderWeatherOverlay();
    // On narrow portrait mobile screens, fit full configured country/alert bounds so the map
    // doesn't open in empty sea between Peninsula and Borneo.
    if (window.innerWidth <= 768 && state.initZoom <= 6.2 && !state.fixedView) {
      const ab = state.serverConfig?.alert_bounds;
      if (Array.isArray(ab) && ab.length === 4) {
        map.fitBounds([[ab[0], ab[1]], [ab[2], ab[3]]], {
          padding: { top: 76, bottom: 92, left: 10, right: 10 },
          duration: 0,
        });
      }
    }
    if (state.grid) {
      updateDomainOutline(state.grid.metadata.wgs84_bounds);
      renderFloodCanvas(true);
    }
  });

  setTimeout(() => {
    if (!initialSimTriggered) {
      initialSimTriggered = true;
      loadInitialLiveOrSim();
    }
  }, 2400);

  let mobileTapTimer = null;
  let mobileLastMultiTouchTs = 0;
  let mobileTouchDownTs = 0;
  const cancelMobileTap = () => {
    if (mobileTapTimer) {
      clearTimeout(mobileTapTimer);
      mobileTapTimer = null;
    }
  };
  const canvas = map.getCanvas();
  if (canvas) {
    canvas.addEventListener('touchstart', (ev) => {
      if (ev.touches && ev.touches.length > 1) {
        mobileLastMultiTouchTs = performance.now();
        cancelMobileTap();
      } else {
        mobileTouchDownTs = performance.now();
      }
    }, { passive: true });
  }
  map.on('dblclick', cancelMobileTap);
  map.on('movestart', cancelMobileTap);
  map.on('zoomstart', cancelMobileTap);

  map.on('mousemove', (e) => handleHover(e.lngLat.lng, e.lngLat.lat));
  map.on('click', (e) => handleMapClick(e.lngLat.lng, e.lngLat.lat, e, {
    cancelMobileTap,
    scheduleMobileTap: (fn) => {
      cancelMobileTap();
      mobileTapTimer = setTimeout(() => {
        mobileTapTimer = null;
        fn();
      }, 260);
    },
    getMobileLastMultiTouchTs: () => mobileLastMultiTouchTs,
    getMobileTouchDownTs: () => mobileTouchDownTs,
  }));
  map.on('moveend', () => {
    renderSecondaryLiveOverlays(false);
    updateFrameTelemetry();
    updateLiveMetrics();
    updateHonestyPill();
    try {
      const c = map.getCenter();
      const z = map.getZoom();
      if (c && Number.isFinite(c.lat) && Number.isFinite(c.lng) && Number.isFinite(z)) {
        const u = new URL(window.location.href);
        u.searchParams.set('lat', c.lat.toFixed(4));
        u.searchParams.set('lon', c.lng.toFixed(4));
        u.searchParams.set('zoom', z.toFixed(2));
        u.searchParams.delete('z');
        window.history.replaceState(null, '', u.pathname + u.search + u.hash);
      }
    } catch (_) {}
  });
  map.on('zoomend', () => updateBeaconsForZoom());
}

function setBasemap(mode) {
  if (state.basemap === mode) return;
  state.basemap = mode;
  layersReady = false;
  lastRasterKey = '';
  document.documentElement.dataset.theme = mode === 'topo' ? 'light' : 'dark';
  document.querySelectorAll('[data-basemap]').forEach((el) => {
    el.classList.toggle('active', el.dataset.basemap === mode);
  });
  map.setStyle(getBasemapStyle(mode));
}

const atlasHydroState = {
  loaded: false,
  available: false,
  loading: false,
  mode: null, // 'pmtiles' | 'geojson' | null
  pmtilesUrl: null,
  pmtilesProtocolRegistered: false,
  pmtilesArchive: null,
  pmtilesArchives: new Map(),
  catchmentsPmtilesUrl: null,
  catchmentsMinZoom: 6,
  catchmentsMaxZoom: 14,
  data: null,
  corridorIndex: [],
  interactionsBound: false,
  activePopup: null,
  origWaterFilters: new Map(),
};

// Minimal dependency-free PMTiles v3 reader (root + leaf directories via HTTP Range).
function _pmReadU64LE(dv, off) {
  const lo = BigInt(dv.getUint32(off, true));
  const hi = BigInt(dv.getUint32(off + 4, true));
  return lo | (hi << 32n);
}

function _pmReadVarintBig(bytes, st) {
  let result = 0n;
  let shift = 0n;
  while (st.pos < bytes.length) {
    const b = BigInt(bytes[st.pos++]);
    result |= (b & 0x7fn) << shift;
    if ((b & 0x80n) === 0n) return result;
    shift += 7n;
  }
  throw new Error('Truncated PMTiles varint');
}

function _pmZxyToTileId(z, x, y) {
  if (z === 0) return 0n;
  const zb = BigInt(z);
  let acc = ((1n << (zb * 2n)) - 1n) / 3n;
  const n = 1n << zb;
  let tx = BigInt(x);
  let ty = BigInt(y);
  let d = 0n;
  for (let s = n >> 1n; s > 0n; s >>= 1n) {
    const rx = (tx & s) > 0n ? 1n : 0n;
    const ry = (ty & s) > 0n ? 1n : 0n;
    d += s * s * ((3n * rx) ^ ry);
    if (ry === 0n) {
      if (rx === 1n) {
        tx = n - 1n - tx;
        ty = n - 1n - ty;
      }
      const tmp = tx;
      tx = ty;
      ty = tmp;
    }
  }
  return acc + d;
}

function _pmParseDir(buf) {
  const bytes = new Uint8Array(buf);
  const st = { pos: 0 };
  const n = Number(_pmReadVarintBig(bytes, st));
  const entries = new Array(n);
  let lastId = 0n;
  for (let i = 0; i < n; i++) {
    lastId += _pmReadVarintBig(bytes, st);
    entries[i] = { tileId: lastId, runLength: 0, length: 0, offset: 0n };
  }
  for (let i = 0; i < n; i++) {
    entries[i].runLength = Number(_pmReadVarintBig(bytes, st));
  }
  for (let i = 0; i < n; i++) {
    entries[i].length = Number(_pmReadVarintBig(bytes, st));
  }
  for (let i = 0; i < n; i++) {
    const raw = _pmReadVarintBig(bytes, st);
    if (raw === 0n && i > 0) {
      entries[i].offset = entries[i - 1].offset + BigInt(entries[i - 1].length);
    } else {
      entries[i].offset = raw - 1n;
    }
  }
  return entries;
}

function _pmFindEntry(entries, tileId) {
  let lo = 0;
  let hi = entries.length - 1;
  while (lo <= hi) {
    const mid = (lo + hi) >> 1;
    const e = entries[mid];
    if (tileId < e.tileId) hi = mid - 1;
    else if (tileId > e.tileId) lo = mid + 1;
    else return e;
  }
  if (hi >= 0) {
    const e = entries[hi];
    if (e.runLength === 0) return e;
    if (tileId < e.tileId + BigInt(e.runLength)) return e;
  }
  return null;
}

async function _pmDecompressGzip(buf) {
  const stream = new Blob([buf]).stream().pipeThrough(new DecompressionStream('gzip'));
  return new Response(stream).arrayBuffer();
}

function createPmtilesArchive(url) {
  const leafCache = new Map();
  let headerPromise = null;

  async function fetchRange(offset, length, signal) {
    const end = Number(offset) + Number(length) - 1;
    const resp = await fetch(url, {
      headers: { Range: `bytes=${Number(offset)}-${end}` },
      signal,
    });
    if (resp.status !== 206 && resp.status !== 200) {
      throw new Error(`PMTiles HTTP ${resp.status}`);
    }
    const buf = await resp.arrayBuffer();
    if (resp.status === 200) {
      return buf.slice(Number(offset), Number(offset) + Number(length));
    }
    return buf;
  }

  async function getHeader() {
    if (!headerPromise) {
      headerPromise = (async () => {
        const initBuf = await fetchRange(0, 16384);
        if (initBuf.byteLength < 127) throw new Error('Invalid PMTiles header length');
        const dv = new DataView(initBuf);
        const magic = String.fromCharCode(...new Uint8Array(initBuf, 0, 7));
        if (magic !== 'PMTiles' || dv.getUint8(7) !== 3) {
          throw new Error('Unsupported PMTiles version');
        }
        const rootOffset = Number(_pmReadU64LE(dv, 8));
        const rootLength = Number(_pmReadU64LE(dv, 16));
        const leafOffset = _pmReadU64LE(dv, 40);
        const tileDataOffset = _pmReadU64LE(dv, 56);
        const internalComp = dv.getUint8(97);
        const tileComp = dv.getUint8(98);
        const minZoom = dv.getUint8(100);
        const maxZoom = dv.getUint8(101);
        let rootBuf = (rootOffset + rootLength <= initBuf.byteLength)
          ? initBuf.slice(rootOffset, rootOffset + rootLength)
          : await fetchRange(rootOffset, rootLength);
        if (internalComp === 2) rootBuf = await _pmDecompressGzip(rootBuf);
        return {
          rootEntries: _pmParseDir(rootBuf),
          leafOffset,
          tileDataOffset,
          internalComp,
          tileComp,
          minZoom,
          maxZoom,
        };
      })();
    }
    return headerPromise;
  }

  async function getLeafEntries(hdr, entry, signal) {
    const key = `${entry.offset}:${entry.length}`;
    if (!leafCache.has(key)) {
      const p = (async () => {
        let buf = await fetchRange(hdr.leafOffset + entry.offset, entry.length, signal);
        if (hdr.internalComp === 2) buf = await _pmDecompressGzip(buf);
        return _pmParseDir(buf);
      })();
      leafCache.set(key, p);
    }
    return leafCache.get(key);
  }

  async function getZxy(z, x, y, signal) {
    const hdr = await getHeader();
    if (z < hdr.minZoom || z > hdr.maxZoom) return null;
    const tileId = _pmZxyToTileId(z, x, y);
    let entries = hdr.rootEntries;
    for (let depth = 0; depth < 4; depth++) {
      const entry = _pmFindEntry(entries, tileId);
      if (!entry) return null;
      if (entry.runLength > 0) {
        let buf = await fetchRange(hdr.tileDataOffset + entry.offset, entry.length, signal);
        if (hdr.tileComp === 2) buf = await _pmDecompressGzip(buf);
        return buf;
      }
      entries = await getLeafEntries(hdr, entry, signal);
    }
    return null;
  }

  return { getHeader, getZxy };
}

function ensurePmtilesProtocolRegistered() {
  if (atlasHydroState.pmtilesProtocolRegistered) return;
  if (typeof maplibregl === 'undefined' || typeof maplibregl.addProtocol !== 'function') return;
  atlasHydroState.pmtilesProtocolRegistered = true;
  maplibregl.addProtocol('pmtiles', async (params, abortController) => {
    const m = /^pmtiles:\/\/(.+)\/(\d+)\/(\d+)\/(\d+)$/.exec(params.url || '');
    if (!m) return { data: new ArrayBuffer(0) };
    const archiveUrl = m[1];
    const arch = atlasHydroState.pmtilesArchives.get(archiveUrl) || atlasHydroState.pmtilesArchive;
    if (!arch) return { data: new ArrayBuffer(0) };
    const z = Number(m[2]);
    const x = Number(m[3]);
    const y = Number(m[4]);
    const buf = await arch.getZxy(z, x, y, abortController?.signal);
    return { data: buf || new ArrayBuffer(0) };
  });
}

function _ringBbox(ring) {
  let minLon = Infinity, minLat = Infinity, maxLon = -Infinity, maxLat = -Infinity;
  for (let i = 0; i < ring.length; i++) {
    const x = ring[i][0], y = ring[i][1];
    if (x < minLon) minLon = x;
    if (y < minLat) minLat = y;
    if (x > maxLon) maxLon = x;
    if (y > maxLat) maxLat = y;
  }
  return [minLon, minLat, maxLon, maxLat];
}

function _pointInRing(lon, lat, ring) {
  let inside = false;
  for (let i = 0, j = ring.length - 1; i < ring.length; j = i++) {
    const xi = ring[i][0], yi = ring[i][1];
    const xj = ring[j][0], yj = ring[j][1];
    if (((yi > lat) !== (yj > lat)) && (lon < (xj - xi) * (lat - yi) / (yj - yi) + xi)) {
      inside = !inside;
    }
  }
  return inside;
}

function buildAtlasCorridorIndex(geo) {
  const out = [];
  if (!geo || !Array.isArray(geo.features)) return out;
  for (const f of geo.features) {
    const p = f?.properties || {};
    const g = f?.geometry;
    if (!g || g.type !== 'Polygon' || !Array.isArray(g.coordinates) || !g.coordinates.length) continue;
    if (p.feature_type && p.feature_type !== 'corridor') continue;
    const outer = g.coordinates[0];
    if (!Array.isArray(outer) || outer.length < 3) continue;
    out.push({
      bbox: _ringBbox(outer),
      rings: g.coordinates,
      riverId: p.river_id ?? null,
      reachId: p.reach_id ?? null,
      riverName: String(p.river_name || '').trim(),
      widthM: Number.isFinite(Number(p.width_m)) ? Number(p.width_m) : null,
    });
  }
  return out;
}

function queryAtlasCorridorLocal(lon, lat) {
  const idx = atlasHydroState.corridorIndex;
  if (!Array.isArray(idx) || !idx.length) return null;
  for (let i = 0; i < idx.length; i++) {
    const c = idx[i];
    const [w, s, e, n] = c.bbox;
    if (lon < w || lon > e || lat < s || lat > n) continue;
    if (!_pointInRing(lon, lat, c.rings[0])) continue;
    let inHole = false;
    for (let h = 1; h < c.rings.length; h++) {
      if (_pointInRing(lon, lat, c.rings[h])) {
        inHole = true;
        break;
      }
    }
    if (!inHole) return c;
  }
  return null;
}

function _escAtlas(v) {
  return String(v ?? '')
    .replace(/&/g, '&amp;')
    .replace(/</g, '&lt;')
    .replace(/>/g, '&gt;')
    .replace(/"/g, '&quot;');
}

function buildCoveredRiverNameAliases(geo) {
  const names = new Set();
  const features = Array.isArray(geo?.features) ? geo.features : [];
  const prefixRe = /^(?:river|riv\.?|r\.?|sungai|sg\.?|batang|btg\.?|rio|fleuve|fluss)\s+/i;
  const suffixRe = /\s+(?:river|riv\.?|r\.?)$/i;

  for (const f of features) {
    const raw = String(f?.properties?.river_name || '').trim();
    if (!raw) continue;
    const low = raw.toLowerCase();
    names.add(low);
    const bare = low.replace(prefixRe, '').replace(suffixRe, '').trim();
    if (bare.length >= 2) {
      names.add(bare);
      names.add(`${bare} river`);
    }
  }
  return Array.from(names);
}

function suppressBasemapWaterwaysForAtlas() {
  if (!map || !map.getStyle()) return;
  const style = map.getStyle();
  const layers = Array.isArray(style.layers) ? style.layers : [];
  const coveredNames = buildCoveredRiverNameAliases(atlasHydroState.data);
  const isCoveredByName = coveredNames.length > 0
    ? [
        'any',
        ['in', ['downcase', ['coalesce', ['get', 'name'], '']], ['literal', coveredNames]],
        ['in', ['downcase', ['coalesce', ['get', 'name_en'], '']], ['literal', coveredNames]],
        ['in', ['downcase', ['coalesce', ['get', 'name:en'], '']], ['literal', coveredNames]],
        ['in', ['downcase', ['coalesce', ['get', 'name_ms'], '']], ['literal', coveredNames]],
      ]
    : false;
  // True name-matched coverage-aware suppression:
  // Suppress vector river/canal lines ONLY when their name matches an Atlas-covered river.
  // Unmapped rivers, canals, and smaller tributaries (stream, drain, ditch, brook) remain visible.
  const notCoveredMajorWaterwayFilter = isCoveredByName
    ? ['!', ['all', ['in', ['get', 'class'], ['literal', ['river', 'canal']]], isCoveredByName]]
    : true;
  // For water fill polygons (which often omit name tags), suppress only named river/canal polygons
  // matching Atlas coverage so ocean, sea, lake, reservoir, and unmapped river polygons remain visible.
  const riverFillClasses = ['river', 'canal', 'riverbank'];
  const notCoveredRiverFillFilter = isCoveredByName
    ? ['!', ['all', ['in', ['get', 'class'], ['literal', riverFillClasses]], isCoveredByName]]
    : true;

  for (const l of layers) {
    const id = l.id || '';
    if (!id || id.startsWith('arus-')) continue;
    const srcLayer = l['source-layer'] || '';
    if (srcLayer === 'waterway' && l.type === 'line') {
      if (!atlasHydroState.origWaterFilters.has(id)) {
        atlasHydroState.origWaterFilters.set(id, l.filter ?? null);
      }
      const orig = atlasHydroState.origWaterFilters.get(id);
      const nextFilter = (orig && notCoveredMajorWaterwayFilter !== true)
        ? ['all', orig, notCoveredMajorWaterwayFilter]
        : (notCoveredMajorWaterwayFilter === true ? orig : notCoveredMajorWaterwayFilter);
      try {
        map.setLayoutProperty(id, 'visibility', 'visible');
        if (nextFilter) map.setFilter(id, nextFilter);
      } catch (_) {}
      continue;
    }
    if (srcLayer === 'water' && l.type === 'fill') {
      if (!atlasHydroState.origWaterFilters.has(id)) {
        atlasHydroState.origWaterFilters.set(id, l.filter ?? null);
      }
      const orig = atlasHydroState.origWaterFilters.get(id);
      const nextFilter = (orig && notCoveredRiverFillFilter !== true)
        ? ['all', orig, notCoveredRiverFillFilter]
        : (notCoveredRiverFillFilter === true ? orig : notCoveredRiverFillFilter);
      try {
        if (nextFilter) map.setFilter(id, nextFilter);
      } catch (_) {}
    }
  }

  for (const legacyId of ['arus-river-halo', 'arus-river-line']) {
    if (map.getLayer(legacyId)) {
      try {
        map.setLayoutProperty(legacyId, 'visibility', 'none');
      } catch (_) {}
    }
  }
}

function bindAtlasHydroInteractions() {
  if (!map || atlasHydroState.interactionsBound) return;
  atlasHydroState.interactionsBound = true;

  const setHoveredReach = (reachId) => {
    if (!map.getLayer('arus-atlas-corridor-highlight')) return;
    const idNum = Number.isFinite(Number(reachId)) ? Number(reachId) : -1;
    const filter = atlasHydroState.mode === 'pmtiles'
      ? ['==', ['get', 'reach_id'], idNum]
      : ['all', ['==', ['get', 'feature_type'], 'corridor'], ['==', ['get', 'reach_id'], idNum]];
    try {
      map.setFilter('arus-atlas-corridor-highlight', filter);
    } catch (_) {}
  };

  const onEnter = (e) => {
    map.getCanvas().style.cursor = 'pointer';
    const props = e.features?.[0]?.properties;
    if (props && props.reach_id !== undefined) {
      setHoveredReach(props.reach_id);
    }
  };
  const onMove = (e) => {
    const props = e.features?.[0]?.properties;
    if (props && props.reach_id !== undefined) {
      setHoveredReach(props.reach_id);
    }
  };
  const onLeave = () => {
    map.getCanvas().style.cursor = '';
    setHoveredReach(-1);
  };
function setSelectedCatchmentSegments(segmentIds) {
  if (!map) return;
  const list = Array.isArray(segmentIds)
    ? [...new Set(segmentIds.map((s) => String(s ?? '').trim()).filter(Boolean))]
    : (segmentIds ? [String(segmentIds).trim()].filter(Boolean) : []);
  const filter = list.length > 0
    ? [
        'any',
        ['in', ['to-string', ['coalesce', ['get', 'segment_id'], '']], ['literal', list]],
        ['in', ['to-string', ['coalesce', ['get', 'reach_id'], '']], ['literal', list]],
      ]
    : ['==', ['get', 'reach_id'], '__none__'];
  for (const lid of ['arus-atlas-catchment-fill', 'arus-atlas-catchment-line']) {
    if (map.getLayer(lid)) {
      try {
        map.setFilter(lid, filter);
      } catch (_) {}
    }
  }
}

  const onClick = (e) => {
    if (state.pinDropMode || state.pickingStressSite || state.tool === 'pick') return;
    const feat = e.features?.[0];
    if (!feat || !feat.properties) return;
    const p = feat.properties;
    if (atlasHydroState.activePopup) {
      try { atlasHydroState.activePopup.remove(); } catch (_) {}
      atlasHydroState.activePopup = null;
    }
    setSelectedCatchmentSegments([]);
    const clickSeq = (atlasHydroState.clickSeq = (atlasHydroState.clickSeq || 0) + 1);
    const riverName = _escAtlas(p.river_name || `Reach ${p.reach_id ?? ''}`.trim() || 'River Corridor');
    const reachId = _escAtlas(p.reach_id ?? '—');
    const widthVal = Number(p.width_m);
    const widthStr = Number.isFinite(widthVal) ? `${widthVal.toFixed(1)} m` : '—';
    const depthVal = Number(p.bankfull_depth_m);
    const depthStr = Number.isFinite(depthVal) ? `${depthVal.toFixed(2)} m` : '—';
    const provStr = _escAtlas(p.provenance || '—');
    const rect = map.getContainer().getBoundingClientRect();
    const w = rect.width || window.innerWidth || 1280;
    const h = rect.height || window.innerHeight || 720;
    const px = e.point ? e.point.x : w * 0.5;
    const py = e.point ? e.point.y : h * 0.5;
    // Middle vertical band: anchor left/right beside the river so neither top navbar nor bottom timeline overlaps.
    const popupAnchor = (py > 260 && py < h - 260)
      ? (px < w * 0.5 ? 'left' : 'right')
      : (py < h * 0.45 ? 'top' : 'bottom');
    const baseHtml = `
      <div class="shelter-popup" style="box-sizing:border-box;width:100%;max-width:320px;padding-right:4px;overflow-wrap:anywhere;word-break:break-word;">
        <div class="shelter-popup-title" style="padding-right:18px;">${riverName}</div>
        <div class="shelter-popup-sub">Atlas river corridor</div>
        <div class="shelter-popup-grid" style="gap:4px 10px;">
          <div><div class="shelter-popup-k">Reach ID</div><div class="shelter-popup-v">${reachId}</div></div>
          <div><div class="shelter-popup-k">Width</div><div class="shelter-popup-v">${widthStr}</div></div>
          <div><div class="shelter-popup-k">Bankfull depth</div><div class="shelter-popup-v">${depthStr}</div></div>
          <div><div class="shelter-popup-k">Provenance</div><div class="shelter-popup-v" style="overflow-wrap:anywhere;word-break:break-word;">${provStr}</div></div>
        </div>
        <div class="atlas-popup-canonical" style="margin-top:5px;padding-top:5px;border-top:1px solid rgba(148,163,184,0.35);font-size:11px;color:#64748b;overflow-wrap:anywhere;word-break:break-word;">
          Resolving canonical segment…
        </div>
      </div>`;
    const popup = new maplibregl.Popup({ anchor: popupAnchor, offset: 12, closeButton: true, closeOnClick: true, maxWidth: '340px' })
      .setLngLat(e.lngLat)
      .setHTML(baseHtml)
      .addTo(map);
    const popEl = popup.getElement();
    if (popEl) popEl.style.zIndex = '40';
    atlasHydroState.activePopup = popup;
    popup.on('close', () => {
      if (atlasHydroState.activePopup === popup) {
        atlasHydroState.activePopup = null;
        setSelectedCatchmentSegments([]);
      }
    });

    const qLat = Number(e.lngLat.lat);
    const qLon = Number(e.lngLat.lng);
    fetch(apiUrl(`api/v1/atlas/query?lat=${qLat.toFixed(6)}&lon=${qLon.toFixed(6)}`))
      .then((r) => (r.ok ? r.json() : null))
      .then((q) => {
        if (!q || atlasHydroState.clickSeq !== clickSeq || atlasHydroState.activePopup !== popup) return;
        const segStatus = String(q.segment_resolution_status || '');
        const isUnresolvedChainage = segStatus === 'unresolved_chainage';
        const segId = (!isUnresolvedChainage && q.segment_id) ? String(q.segment_id) : '';
        const upIds = (!isUnresolvedChainage && Array.isArray(q.upstream_segment_ids))
          ? q.upstream_segment_ids.map((s) => String(s)).filter(Boolean)
          : [];
        // Highlight ONLY the exact resolved segment by default (never fabricate on unresolved_chainage).
        if (segId) {
          setSelectedCatchmentSegments([segId]);
        } else {
          setSelectedCatchmentSegments([]);
        }
        const host = popup.getElement()?.querySelector('.atlas-popup-canonical');
        if (!host) return;
        if (isUnresolvedChainage) {
          const revHtml = _escAtlas(q.graph_revision || '—');
          host.style.color = '#b45309';
          host.innerHTML = `<div style="font-weight:600;">Unresolved segment (chainage unavailable)</div><div class="shelter-popup-k" style="margin-top:3px;overflow-wrap:anywhere;">Graph rev: ${revHtml}</div>`;
          return;
        }
        const chVal = Number(q.chainage_m);
        const locVal = q.local_area_km2 === null || q.local_area_km2 === undefined ? NaN : Number(q.local_area_km2);
        const upVal = q.upstream_area_km2 === null || q.upstream_area_km2 === undefined ? NaN : Number(q.upstream_area_km2);
        const segHtml = segId ? _escAtlas(segId) : '—';
        const chHtml = Number.isFinite(chVal) ? `${(chVal / 1000).toFixed(2)} km` : '—';
        const locHtml = Number.isFinite(locVal) ? `${locVal.toFixed(1)} km²` : '—';
        const upHtml = Number.isFinite(upVal) ? `${upVal.toFixed(1)} km²` : 'Unknown';
        const statusHtml = _escAtlas(q.ownership_status || '—');
        const srcHtml = _escAtlas(q.area_source || '—');
        const revHtml = _escAtlas(q.graph_revision || '—');
        const showUpBtn = upIds.length > 1 || (upIds.length === 1 && upIds[0] !== segId);
        const btnHtml = showUpBtn
          ? `<button type="button" class="atlas-up-toggle" style="margin-top:6px;width:100%;padding:4px 8px;font-size:11px;font-weight:600;border-radius:6px;border:1px solid #0284c7;background:rgba(14,165,233,0.10);color:#0369a1;cursor:pointer;">Highlight upstream catchment (${upIds.length})</button>`
          : '';
        host.style.color = '';
        host.innerHTML = `
          <div class="shelter-popup-grid" style="gap:4px 10px;">
            <div><div class="shelter-popup-k">Segment ID</div><div class="shelter-popup-v" style="overflow-wrap:anywhere;">${segHtml}</div></div>
            <div><div class="shelter-popup-k">Chainage</div><div class="shelter-popup-v">${chHtml}</div></div>
            <div><div class="shelter-popup-k">Local area</div><div class="shelter-popup-v">${locHtml}</div></div>
            <div><div class="shelter-popup-k">Upstream area</div><div class="shelter-popup-v">${upHtml}</div></div>
            <div><div class="shelter-popup-k">Ownership</div><div class="shelter-popup-v">${statusHtml}</div></div>
            <div><div class="shelter-popup-k">Area source</div><div class="shelter-popup-v" style="overflow-wrap:anywhere;word-break:break-word;">${srcHtml}</div></div>
          </div>
          <div class="shelter-popup-k" style="margin-top:4px;overflow-wrap:anywhere;">Graph rev: ${_escAtlas(revHtml)}</div>
          ${btnHtml}`;
        const btn = host.querySelector('.atlas-up-toggle');
        if (btn) {
          let showingUpstream = false;
          btn.addEventListener('click', (ev) => {
            ev.stopPropagation();
            showingUpstream = !showingUpstream;
            if (showingUpstream) {
              const allIds = segId ? [segId, ...upIds] : upIds;
              setSelectedCatchmentSegments(allIds);
              btn.textContent = 'Show selected segment only';
              btn.style.background = '#0284c7';
              btn.style.color = '#ffffff';
            } else {
              setSelectedCatchmentSegments(segId ? [segId] : []);
              btn.textContent = `Highlight upstream catchment (${upIds.length})`;
              btn.style.background = 'rgba(14,165,233,0.10)';
              btn.style.color = '#0369a1';
            }
          });
        }
      })
      .catch(() => {
        if (atlasHydroState.clickSeq !== clickSeq || atlasHydroState.activePopup !== popup) return;
        const host = popup.getElement()?.querySelector('.atlas-popup-canonical');
        if (host) host.textContent = 'Canonical catchment lookup unavailable.';
      });
    fetch(apiUrl(`api/v1/atlas/drainage?lat=${qLat.toFixed(6)}&lon=${qLon.toFixed(6)}`))
      .then((r) => (r.ok ? r.json() : null))
      .then((d) => {
        if (!d || !d.found || atlasHydroState.clickSeq !== clickSeq || atlasHydroState.activePopup !== popup) return;
        const host = popup.getElement()?.querySelector('.atlas-popup-canonical');
        if (!host) return;
        const wrap = document.createElement('div');
        wrap.className = 'atlas-popup-drainage';
        wrap.style.cssText = 'margin-top:5px;padding-top:5px;border-top:1px solid rgba(148,163,184,0.3);';
        wrap.innerHTML = _formatDrainageHtml(d);
        host.appendChild(wrap);
      })
      .catch(() => {});
  };

  for (const layerId of ['arus-atlas-corridor-fill', 'arus-atlas-centerline']) {
    map.on('mouseenter', layerId, onEnter);
    map.on('mousemove', layerId, onMove);
    map.on('mouseleave', layerId, onLeave);
    map.on('click', layerId, onClick);
  }
}

function applyAtlasHydroLayers() {
  if (!map || !map.getStyle() || !atlasHydroState.available) return;
  const isPmtiles = atlasHydroState.mode === 'pmtiles' && Boolean(atlasHydroState.pmtilesUrl);
  if (!isPmtiles && !atlasHydroState.data) return;
  const isDark = state.basemap !== 'topo';
  const beforeLabels = findFirstLabelLayerId();
  const anchor = findFloodInsertBeforeId() || beforeLabels;

  suppressBasemapWaterwaysForAtlas();

  if (!map.getSource('arus-atlas-hydro')) {
    if (isPmtiles) {
      map.addSource('arus-atlas-hydro', {
        type: 'vector',
        tiles: [`pmtiles://${atlasHydroState.pmtilesUrl}/{z}/{x}/{y}`],
        minzoom: atlasHydroState.pmtilesMinZoom ?? 6,
        maxzoom: atlasHydroState.pmtilesMaxZoom ?? 14,
      });
    } else {
      map.addSource('arus-atlas-hydro', {
        type: 'geojson',
        data: atlasHydroState.data,
      });
    }
  } else if (!isPmtiles) {
    try {
      map.getSource('arus-atlas-hydro').setData(atlasHydroState.data);
    } catch (_) {}
  }

  const corridorExtra = isPmtiles
    ? { 'source-layer': 'corridors' }
    : { filter: ['==', ['get', 'feature_type'], 'corridor'] };
  const centerlineExtra = isPmtiles
    ? { 'source-layer': 'centerlines' }
    : { filter: ['==', ['get', 'feature_type'], 'centerline'] };
  const highlightExtra = isPmtiles
    ? { 'source-layer': 'corridors', filter: ['==', ['get', 'reach_id'], -1] }
    : { filter: ['all', ['==', ['get', 'feature_type'], 'corridor'], ['==', ['get', 'reach_id'], -1]] };

  if (!map.getLayer('arus-atlas-corridor-fill')) {
    map.addLayer(
      {
        id: 'arus-atlas-corridor-fill',
        type: 'fill',
        source: 'arus-atlas-hydro',
        ...corridorExtra,
        paint: {
          'fill-color': isDark ? '#1e4976' : '#8ecae6',
          'fill-opacity': isDark ? 0.88 : 0.90,
        },
      },
      anchor,
    );
  }
  if (!map.getLayer('arus-atlas-corridor-bank')) {
    map.addLayer(
      {
        id: 'arus-atlas-corridor-bank',
        type: 'line',
        source: 'arus-atlas-hydro',
        ...corridorExtra,
        paint: {
          'line-color': isDark ? '#38bdf8' : '#0284c7',
          'line-width': ['interpolate', ['linear'], ['zoom'], 8, 0.45, 12, 0.9, 15, 1.4],
          'line-opacity': isDark ? 0.65 : 0.60,
        },
        layout: { 'line-cap': 'round', 'line-join': 'round' },
      },
      anchor,
    );
  }
  if (!map.getLayer('arus-atlas-centerline')) {
    map.addLayer(
      {
        id: 'arus-atlas-centerline',
        type: 'line',
        source: 'arus-atlas-hydro',
        ...centerlineExtra,
        paint: {
          'line-color': isDark ? '#7dd3fc' : '#0369a1',
          'line-width': ['interpolate', ['linear'], ['zoom'], 6, 0.6, 10, 0.95, 13, 1.25, 15, 1.75],
          'line-opacity': isDark ? 0.72 : 0.62,
        },
        layout: { 'line-cap': 'round', 'line-join': 'round' },
      },
      anchor,
    );
  }
  if (!map.getLayer('arus-atlas-corridor-highlight')) {
    map.addLayer(
      {
        id: 'arus-atlas-corridor-highlight',
        type: 'line',
        source: 'arus-atlas-hydro',
        ...highlightExtra,
        paint: {
          'line-color': isDark ? '#facc15' : '#0c4a6e',
          'line-width': 2.2,
          'line-opacity': 0.95,
        },
        layout: { 'line-cap': 'round', 'line-join': 'round' },
      },
      anchor,
    );
  }

  if (atlasHydroState.catchmentsPmtilesUrl) {
    if (!map.getSource('arus-atlas-catchments')) {
      map.addSource('arus-atlas-catchments', {
        type: 'vector',
        tiles: [`pmtiles://${atlasHydroState.catchmentsPmtilesUrl}/{z}/{x}/{y}`],
        minzoom: atlasHydroState.catchmentsMinZoom ?? 6,
        maxzoom: atlasHydroState.catchmentsMaxZoom ?? 14,
      });
    }
    const corridorFillBefore = map.getLayer('arus-atlas-corridor-fill') ? 'arus-atlas-corridor-fill' : anchor;
    if (!map.getLayer('arus-atlas-catchment-fill')) {
      map.addLayer(
        {
          id: 'arus-atlas-catchment-fill',
          type: 'fill',
          source: 'arus-atlas-catchments',
          'source-layer': 'catchments',
          filter: ['==', ['get', 'reach_id'], '__none__'],
          paint: {
            'fill-color': isDark ? 'rgba(56, 189, 248, 0.18)' : 'rgba(14, 165, 233, 0.16)',
            'fill-opacity': 1.0,
          },
        },
        corridorFillBefore,
      );
    }
    if (!map.getLayer('arus-atlas-catchment-line')) {
      map.addLayer(
        {
          id: 'arus-atlas-catchment-line',
          type: 'line',
          source: 'arus-atlas-catchments',
          'source-layer': 'catchments',
          filter: ['==', ['get', 'reach_id'], '__none__'],
          paint: {
            'line-color': isDark ? '#38bdf8' : '#0284c7',
            'line-width': 1.6,
            'line-dasharray': [3, 2],
            'line-opacity': 0.85,
          },
        },
        corridorFillBefore,
      );
    }
  }

  bindAtlasHydroInteractions();
  mountEngineeringDiagnosticsControls();
  applyActiveDiagnosticLayers();
}

const DIAGNOSTIC_PMTILES_SPECS = [
  {
    key: 'coastal_audit',
    checkboxId: 'ov-diag-coastal-audit',
    label: 'Coastal Terminal Audit',
    file: 'coastal-terminal-audit.pmtiles',
    sourceId: 'arus-diag-coastal-audit',
    lineLayerId: null,
    pointLayerId: 'arus-diag-coastal-audit-pt',
    sourceLayer: 'terminal_endpoints',
    color: '#e11d48',
  },
  {
    key: 'drainage_divides',
    checkboxId: 'ov-diag-drainage-divides',
    label: 'Drainage Divides',
    file: 'drainage-divides.pmtiles',
    sourceId: 'arus-diag-drainage-divides',
    lineLayerId: 'arus-diag-drainage-divides-line',
    pointLayerId: null,
    sourceLayer: 'drainage_divides',
    color: '#9333ea',
  },
  {
    key: 'solver_forcing',
    checkboxId: 'ov-diag-solver-forcing',
    label: 'Solver Forcing Audit',
    file: 'solver-forcing-audit.pmtiles',
    sourceId: 'arus-diag-solver-forcing',
    lineLayerId: null,
    pointLayerId: 'arus-diag-solver-forcing-pt',
    sourceLayer: 'solver_forcing_reaches',
    color: '#d97706',
  },
  {
    key: 'crosswalk_diagnostics',
    checkboxId: 'ov-diag-crosswalk-diagnostics',
    label: 'Crosswalk Diagnostics',
    file: 'crosswalk-diagnostics.pmtiles',
    sourceId: 'arus-diag-crosswalk-diagnostics',
    lineLayerId: 'arus-diag-crosswalk-diagnostics-line',
    pointLayerId: 'arus-diag-crosswalk-diagnostics-pt',
    sourceLayer: 'crosswalk_diagnostics',
    color: '#0891b2',
  },
  {
    key: 'topology_repairs',
    checkboxId: 'ov-diag-topology-repairs',
    label: 'Topology Repairs',
    file: 'topology-repairs.pmtiles',
    sourceId: 'arus-diag-topology-repairs',
    lineLayerId: 'arus-diag-topology-repairs-line',
    pointLayerId: 'arus-diag-topology-repairs-pt',
    sourceLayer: 'topology_repairs',
    color: '#2563eb',
  },
  {
    key: 'degenerate_geometry',
    checkboxId: 'ov-diag-degenerate-geometry',
    label: 'Degenerate Geometry',
    file: 'degenerate-geometry.pmtiles',
    sourceId: 'arus-diag-degenerate-geometry',
    lineLayerId: null,
    pointLayerId: 'arus-diag-degenerate-geometry-pt',
    sourceLayer: 'degenerate_geometry',
    color: '#7c3aed',
  },
  {
    key: 'runoff_destination',
    checkboxId: 'ov-diag-runoff-destination',
    label: 'Runoff Destination',
    file: 'runoff-destination.pmtiles',
    sourceId: 'arus-diag-runoff-destination',
    lineLayerId: 'arus-diag-runoff-destination-line',
    pointLayerId: 'arus-diag-runoff-destination-pt',
    sourceLayer: 'runoff_destination',
    color: '#0d9488',
  },
  {
    key: 'interface_flux',
    checkboxId: 'ov-diag-interface-flux',
    label: 'Interface Flux',
    file: 'interface-flux.pmtiles',
    sourceId: 'arus-diag-interface-flux',
    lineLayerId: 'arus-diag-interface-flux-line',
    pointLayerId: 'arus-diag-interface-flux-pt',
    sourceLayer: 'interface_flux',
    color: '#0284c7',
  },
  {
    key: 'hydrology_state',
    checkboxId: 'ov-diag-hydrology-state',
    label: 'Hydrology State',
    file: 'hydrology-state.pmtiles',
    sourceId: 'arus-diag-hydrology-state',
    lineLayerId: null,
    pointLayerId: 'arus-diag-hydrology-state-pt',
    sourceLayer: 'hydrology_state',
    color: '#4f46e5',
  },
  {
    key: 'forecast_error',
    checkboxId: 'ov-diag-forecast-error',
    label: 'Forecast Error',
    file: 'forecast-error.pmtiles',
    sourceId: 'arus-diag-forecast-error',
    lineLayerId: null,
    pointLayerId: 'arus-diag-forecast-error-pt',
    sourceLayer: 'forecast_error',
    color: '#ea580c',
  },
  {
    key: 'gauge_observability',
    checkboxId: 'ov-diag-gauge-observability',
    label: 'Gauge Observability (G4 Shadow / G5 Validated / Unverified)',
    file: 'gauge-observability.pmtiles',
    sourceId: 'arus-diag-gauge-observability',
    lineLayerId: null,
    pointLayerId: 'arus-diag-gauge-observability-pt',
    sourceLayer: 'gauge_observability',
    color: '#2563eb',
  },
  {
    key: 'patch_conflicts',
    checkboxId: 'ov-diag-patch-conflicts',
    label: 'Patch Conflicts',
    file: 'patch-conflicts.pmtiles',
    sourceId: 'arus-diag-patch-conflicts',
    lineLayerId: 'arus-diag-patch-conflicts-line',
    pointLayerId: 'arus-diag-patch-conflicts-pt',
    sourceLayer: 'patch_conflicts',
    color: '#db2777',
  },
  {
    key: 'routing_disagreement',
    checkboxId: 'ov-diag-routing-disagreement',
    label: 'Routing Disagreement',
    file: 'routing-disagreement.pmtiles',
    sourceId: 'arus-diag-routing-disagreement',
    lineLayerId: null,
    pointLayerId: 'arus-diag-routing-disagreement-pt',
    sourceLayer: 'routing_disagreement',
    color: '#e11d48',
  },
  {
    key: 'terrain_routing_uncertainty',
    checkboxId: 'ov-diag-terrain-uncertainty',
    label: 'Terrain Routing Uncertainty',
    file: 'terrain-routing-uncertainty.pmtiles',
    sourceId: 'arus-diag-terrain-uncertainty',
    lineLayerId: 'arus-diag-terrain-uncertainty-fill',
    pointLayerId: 'arus-diag-terrain-uncertainty-pt',
    sourceLayer: 'terrain_routing_uncertainty',
    color: '#16a34a',
  },
  {
    key: 'routing_destination_uncertainty',
    checkboxId: 'ov-diag-routing-dest-uncertainty',
    label: 'Routing Destination Uncertainty',
    file: 'routing-destination-uncertainty.pmtiles',
    sourceId: 'arus-diag-routing-dest-uncertainty',
    lineLayerId: 'arus-diag-routing-dest-uncertainty-fill',
    pointLayerId: 'arus-diag-routing-dest-uncertainty-pt',
    sourceLayer: 'routing_destination_uncertainty',
    color: '#16a34a',
  },
  {
    key: 'gauge_upstream_coverage',
    checkboxId: 'ov-diag-gauge-upstream-coverage',
    label: 'Gauge Upstream Coverage',
    file: 'gauge-upstream-coverage.pmtiles',
    sourceId: 'arus-diag-gauge-upstream-coverage',
    lineLayerId: null,
    pointLayerId: 'arus-diag-gauge-upstream-coverage-pt',
    sourceLayer: 'gauge_upstream_coverage',
    color: '#16a34a',
  },
  {
    key: 'hydraulic_instability',
    checkboxId: 'ov-diag-hydraulic-instability',
    label: 'Hydraulic Instability',
    file: 'hydraulic-instability.pmtiles',
    sourceId: 'arus-diag-hydraulic-instability',
    lineLayerId: null,
    pointLayerId: 'arus-diag-hydraulic-instability-pt',
    sourceLayer: 'hydraulic_instability',
    color: '#dc2626',
  },
  {
    key: 'assimilation_innovation',
    checkboxId: 'ov-diag-assimilation-innovation',
    label: 'Assimilation Innovation',
    file: 'assimilation-innovation.pmtiles',
    sourceId: 'arus-diag-assimilation-innovation',
    lineLayerId: null,
    pointLayerId: 'arus-diag-assimilation-innovation-pt',
    sourceLayer: 'assimilation_innovation',
    color: '#2563eb',
  },
  {
    key: 'assimilation_storage',
    checkboxId: 'ov-diag-assimilation-storage',
    label: 'Assimilation Storage',
    file: 'assimilation-storage.pmtiles',
    sourceId: 'arus-diag-assimilation-storage',
    lineLayerId: null,
    pointLayerId: 'arus-diag-assimilation-storage-pt',
    sourceLayer: 'assimilation_storage',
    color: '#9333ea',
  },
  {
    key: 'forecast_skill',
    checkboxId: 'ov-diag-forecast-skill',
    label: 'Forecast Skill',
    file: 'forecast-skill.pmtiles',
    sourceId: 'arus-diag-forecast-skill',
    lineLayerId: null,
    pointLayerId: 'arus-diag-forecast-skill-pt',
    sourceLayer: 'forecast_skill',
    color: '#16a34a',
  },
];

const diagnosticLayerState = {
  mounted: false,
  releaseFetched: false,
  enabled: {
    coastal_audit: false,
    drainage_divides: false,
    solver_forcing: false,
    crosswalk_diagnostics: false,
    topology_repairs: false,
    degenerate_geometry: false,
    runoff_destination: false,
    interface_flux: false,
    hydrology_state: false,
    forecast_error: false,
    gauge_observability: false,
    patch_conflicts: false,
    routing_disagreement: false,
    terrain_routing_uncertainty: false,
    routing_destination_uncertainty: false,
    gauge_upstream_coverage: false,
    hydraulic_instability: false,
    assimilation_innovation: false,
    assimilation_storage: false,
    forecast_skill: false,
  },
  loadedUrls: new Map(),
  unavailable: new Set(),
};

function _formatDrainageHtml(d) {
  const esc = (v) => _escAtlas(v === null || v === undefined || v === '' ? '—' : String(v));
  if (d.status === 'unknown' || d.resolution_sufficient === false) {
    const resM = Number(d.terrain_resolution_m);
    const resStr = Number.isFinite(resM) ? `${resM} m` : '—';
    return `
      <div style="font-weight:600;color:#b45309;">Drainage basin: unknown (insufficient terrain resolution)</div>
      <div class="shelter-popup-grid" style="gap:4px 10px;margin-top:4px;">
        <div><div class="shelter-popup-k">Terrain resolution</div><div class="shelter-popup-v">${esc(resStr)}</div></div>
        <div><div class="shelter-popup-k">Ownership method</div><div class="shelter-popup-v" style="overflow-wrap:anywhere;">${esc(d.ownership_method)}</div></div>
      </div>
      <div class="shelter-popup-k" style="margin-top:4px;overflow-wrap:anywhere;">Release ID: ${esc(d.release_id)}</div>`;
  }
  const resM = Number(d.terrain_resolution_m);
  const resStr = Number.isFinite(resM) ? `${resM} m` : '—';
  const confStr = d.confidence_uncalibrated === null || d.confidence_uncalibrated === undefined
    ? 'uncalibrated'
    : `${String(d.confidence_uncalibrated)} (uncalibrated)`;
  return `
    <div class="shelter-popup-grid" style="gap:4px 10px;">
      <div><div class="shelter-popup-k">Drainage basin</div><div class="shelter-popup-v" style="overflow-wrap:anywhere;">${esc(d.drainage_basin)}</div></div>
      <div><div class="shelter-popup-k">Receiving reach</div><div class="shelter-popup-v" style="overflow-wrap:anywhere;">${esc(d.receiving_reach)}</div></div>
      <div><div class="shelter-popup-k">Runoff destination</div><div class="shelter-popup-v" style="overflow-wrap:anywhere;">${esc(d.runoff_destination_kind || d.downstream_destination)}</div></div>
      <div><div class="shelter-popup-k">Terrain resolution</div><div class="shelter-popup-v">${esc(resStr)}</div></div>
      <div><div class="shelter-popup-k">Ownership method</div><div class="shelter-popup-v" style="overflow-wrap:anywhere;">${esc(d.ownership_method)}</div></div>
      <div><div class="shelter-popup-k">Confidence</div><div class="shelter-popup-v" style="overflow-wrap:anywhere;">${esc(confStr)}</div></div>
    </div>
    <div class="shelter-popup-k" style="margin-top:4px;overflow-wrap:anywhere;">Release ID: ${esc(d.release_id)}</div>`;
}

function openLandDrainageInspector(lon, lat, evt) {
  if (!map || typeof maplibregl === 'undefined') return;
  const hitLayers = ['arus-atlas-corridor-fill', 'arus-atlas-centerline', 'arus-synoptic-dots-circle'].filter((id) => map.getLayer(id));
  if (hitLayers.length && evt?.point) {
    const hits = map.queryRenderedFeatures(evt.point, { layers: hitLayers });
    if (hits && hits.length) return;
  }
  const clickSeq = (atlasHydroState.clickSeq = (atlasHydroState.clickSeq || 0) + 1);
  if (atlasHydroState.activePopup) {
    try { atlasHydroState.activePopup.remove(); } catch (_) {}
    atlasHydroState.activePopup = null;
  }
  const container = map.getContainer();
  const w = container?.clientWidth || 1200;
  const h = container?.clientHeight || 800;
  const px = evt?.point?.x ?? w / 2;
  const py = evt?.point?.y ?? h / 2;
  let popupAnchor = 'bottom';
  if (py < 260) popupAnchor = 'top';
  else if (py < h - 260) popupAnchor = px < w / 2 ? 'left' : 'right';
  const popup = new maplibregl.Popup({ anchor: popupAnchor, offset: 12, closeButton: true, closeOnClick: true, maxWidth: '340px' })
    .setLngLat([lon, lat])
    .setHTML(`<div class="shelter-popup" style="box-sizing:border-box;width:100%;max-width:320px;padding-right:4px;overflow-wrap:anywhere;"><div class="shelter-popup-title" style="padding-right:18px;">Catchment Drainage</div><div class="shelter-popup-sub">${lat.toFixed(5)}°, ${lon.toFixed(5)}°</div><div class="atlas-drainage-body" style="margin-top:5px;font-size:11px;color:#64748b;">Resolving terrain ownership…</div></div>`)
    .addTo(map);
  const popEl = popup.getElement();
  if (popEl) popEl.style.zIndex = '40';
  atlasHydroState.activePopup = popup;
  popup.on('close', () => {
    if (atlasHydroState.activePopup === popup) atlasHydroState.activePopup = null;
  });
  fetch(apiUrl(`api/v1/atlas/drainage?lat=${lat.toFixed(6)}&lon=${lon.toFixed(6)}`))
    .then((r) => (r.ok ? r.json() : null))
    .then((d) => {
      if (atlasHydroState.clickSeq !== clickSeq || atlasHydroState.activePopup !== popup) return;
      const body = popup.getElement()?.querySelector('.atlas-drainage-body');
      if (!body) return;
      if (!d || !d.found) {
        body.textContent = 'No terrain drainage ownership record at this coordinate.';
        return;
      }
      body.style.color = '';
      body.innerHTML = _formatDrainageHtml(d);
    })
    .catch(() => {
      if (atlasHydroState.clickSeq !== clickSeq || atlasHydroState.activePopup !== popup) return;
      const body = popup.getElement()?.querySelector('.atlas-drainage-body');
      if (body) body.textContent = 'Terrain drainage lookup unavailable.';
    });
}

async function ensureDiagnosticPmtilesLoaded(spec) {
  if (diagnosticLayerState.loadedUrls.has(spec.key)) return diagnosticLayerState.loadedUrls.get(spec.key);
  if (diagnosticLayerState.unavailable.has(spec.key)) return null;
  try {
    const url = new URL(apiUrl(`api/v1/atlas/tiles/${spec.file}`), window.location.href).href;
    const head = await fetch(url, { method: 'HEAD', cache: 'no-cache' });
    if (!head.ok || typeof DecompressionStream !== 'function') {
      diagnosticLayerState.unavailable.add(spec.key);
      return null;
    }
    ensurePmtilesProtocolRegistered();
    const arch = createPmtilesArchive(url);
    const hdr = await arch.getHeader();
    atlasHydroState.pmtilesArchives.set(url, arch);
    const rec = { url, minZoom: hdr.minZoom, maxZoom: hdr.maxZoom };
    diagnosticLayerState.loadedUrls.set(spec.key, rec);
    return rec;
  } catch (_) {
    diagnosticLayerState.unavailable.add(spec.key);
    return null;
  }
}

function applyActiveDiagnosticLayers() {
  if (!map || !map.getStyle()) return;
  for (const spec of DIAGNOSTIC_PMTILES_SPECS) {
    const on = Boolean(diagnosticLayerState.enabled[spec.key]);
    const rec = diagnosticLayerState.loadedUrls.get(spec.key);
    if (!on || !rec) {
      for (const lid of [spec.lineLayerId, spec.pointLayerId]) {
        if (lid && map.getLayer(lid)) {
          try { map.setLayoutProperty(lid, 'visibility', 'none'); } catch (_) {}
        }
      }
      continue;
    }
    if (!map.getSource(spec.sourceId)) {
      map.addSource(spec.sourceId, {
        type: 'vector',
        tiles: [`pmtiles://${rec.url}/{z}/{x}/{y}`],
        minzoom: rec.minZoom ?? 6,
        maxzoom: rec.maxZoom ?? 14,
      });
    }
    if (spec.lineLayerId) {
      if (!map.getLayer(spec.lineLayerId)) {
        try {
          const isPolyFill = spec.key === 'terrain_routing_uncertainty' || spec.key === 'routing_destination_uncertainty';
          const lineLayerDef = isPolyFill
            ? {
                id: spec.lineLayerId,
                type: 'fill',
                source: spec.sourceId,
                'source-layer': spec.sourceLayer,
                filter: ['any', ['==', ['geometry-type'], 'Polygon'], ['==', ['geometry-type'], 'MultiPolygon']],
                paint: {
                  'fill-color': ['match', ['get', 'u_class'], 'agree', '#16a34a', 'strong', '#86efac', 'moderate', '#eab308', 'material', '#f97316', 'ambiguous', '#dc2626', 'insufficient', '#94a3b8', '#94a3b8'],
                  'fill-opacity': 0.38,
                },
              }
            : {
                id: spec.lineLayerId,
                type: 'line',
                source: spec.sourceId,
                'source-layer': spec.sourceLayer,
                paint: {
                  'line-color': spec.key === 'crosswalk_diagnostics'
                    ? ['match', ['get', 'mapping_status'], 'confirmed', '#0891b2', 'ambiguous', '#f59e0b', '#e11d48']
                    : spec.key === 'topology_repairs'
                      ? ['case', ['==', ['get', 'd8_verified'], true], '#16a34a', '#2563eb']
                      : spec.key === 'interface_flux'
                        ? ['case', ['<', ['coalesce', ['get', 'signed_flux_m3_s'], 0], 0], '#e11d48', '#0284c7']
                        : spec.color,
                  'line-width': ['interpolate', ['linear'], ['zoom'], 6, 1.8, 12, 2.8, 15, 3.6],
                  'line-opacity': 0.95,
                  'line-dasharray': spec.key === 'drainage_divides' ? [4, 2] : [2, 0],
                },
              };
          if (!isPolyFill && spec.pointLayerId) {
            lineLayerDef.filter = ['any', ['==', ['geometry-type'], 'LineString'], ['==', ['geometry-type'], 'MultiLineString']];
          }
          map.addLayer(lineLayerDef);
        } catch (err) {
          console.error('diag addLayer failed', spec.lineLayerId, err);
        }
      } else {
        try { map.setLayoutProperty(spec.lineLayerId, 'visibility', 'visible'); } catch (_) {}
      }
    }
    if (spec.pointLayerId) {
      if (!map.getLayer(spec.pointLayerId)) {
        try {
          const ptLayerDef = {
            id: spec.pointLayerId,
            type: 'circle',
            source: spec.sourceId,
            'source-layer': spec.sourceLayer,
            paint: {
              'circle-color': spec.key === 'coastal_audit'
                ? ['case', ['==', ['get', 'code'], 'OK'], '#10b981', '#e11d48']
                : spec.key === 'crosswalk_diagnostics'
                  ? ['match', ['get', 'mapping_status'], 'confirmed', '#0891b2', 'ambiguous', '#f59e0b', '#e11d48']
                  : spec.key === 'topology_repairs'
                    ? ['case', ['==', ['get', 'd8_verified'], true], '#16a34a', '#dc2626']
                    : spec.key === 'interface_flux'
                      ? ['case', ['<', ['coalesce', ['get', 'signed_flux_m3_s'], 0], 0], '#e11d48', '#0284c7']
                      : spec.key === 'forecast_error'
                        ? ['case', ['>', ['coalesce', ['get', 'skill_vs_b0'], 0], 0], '#16a34a', '#dc2626']
                        : spec.key === 'gauge_observability'
                          ? ['match', ['get', 'obs_class'], 'G0', '#64748b', 'G1', '#dc2626', 'G2', '#ea580c', 'G3', '#9333ea', 'G4', '#2563eb', 'G5', '#16a34a', 'Unverified', '#94a3b8', '#94a3b8']
                          : spec.key === 'terrain_routing_uncertainty' || spec.key === 'routing_destination_uncertainty'
                            ? ['match', ['get', 'u_class'], 'agree', '#16a34a', 'strong', '#86efac', 'moderate', '#eab308', 'material', '#f97316', 'ambiguous', '#dc2626', 'insufficient', '#94a3b8', '#94a3b8']
                            : spec.key === 'gauge_upstream_coverage'
                              ? ['step', ['coalesce', ['get', 'crosswalk_coverage'], 0], '#dc2626', 0.5, '#f97316', 0.9, '#16a34a']
                              : spec.key === 'hydraulic_instability'
                                ? ['case', ['==', ['get', 'status'], 'evaluated'], ['case', ['>', ['coalesce', ['get', 'max_cfl'], 0], 2.0], '#f59e0b', '#16a34a'], '#dc2626']
                                : spec.key === 'assimilation_innovation'
                                  ? ['step', ['coalesce', ['get', 'innovation_m'], 0], '#2563eb', -0.05, '#64748b', 0.05, '#dc2626']
                                  : spec.key === 'assimilation_storage'
                                    ? ['step', ['coalesce', ['get', 'dv_assim_m3'], 0], '#2563eb', -100000, '#64748b', 100000, '#dc2626']
                                    : spec.key === 'forecast_skill'
                                      ? ['case', ['>', ['coalesce', ['get', 'skill_vs_persistence'], 0], 0], '#16a34a', '#dc2626']
                                      : spec.color,
              'circle-radius': ['interpolate', ['linear'], ['zoom'], 6, 4.5, 12, 6.5, 15, 8.5],
              'circle-stroke-color': '#ffffff',
              'circle-stroke-width': 1.5,
              'circle-opacity': 0.96,
            },
          };
          if (spec.lineLayerId) {
            ptLayerDef.filter = ['any', ['==', ['geometry-type'], 'Point'], ['==', ['geometry-type'], 'MultiPoint']];
          }
          map.addLayer(ptLayerDef);
        } catch (err) {
          console.error('diag addLayer failed', spec.pointLayerId, err);
        }
      } else {
        try { map.setLayoutProperty(spec.pointLayerId, 'visibility', 'visible'); } catch (_) {}
      }
    }
  }
}

function mountEngineeringDiagnosticsControls() {
  if (diagnosticLayerState.mounted) return;
  const anchorEl = $('weather-legend');
  if (!anchorEl || !anchorEl.parentElement) return;
  diagnosticLayerState.mounted = true;
  const details = document.createElement('details');
  details.id = 'eng-diag-section';
  details.style.cssText = 'margin-top:8px;padding-top:6px;border-top:1px solid rgba(148,163,184,0.3);font-size:11px;max-height:210px;overflow-y:auto;padding-right:2px;';
  const summary = document.createElement('summary');
  summary.textContent = 'Engineering Diagnostics';
  summary.style.cssText = 'cursor:pointer;font-weight:600;color:var(--ink-2, #475569);user-select:none;';
  details.appendChild(summary);
  const note = document.createElement('div');
  note.textContent = 'Terrain confidence: Configuration agreement (uncalibrated)';
  note.style.cssText = 'margin:4px 0 3px;font-size:10px;color:#64748b;line-height:1.3;';
  details.appendChild(note);
  const relEl = document.createElement('div');
  relEl.id = 'eng-diag-release';
  relEl.textContent = 'Release: loading...';
  relEl.style.cssText = 'margin:0 0 5px;font-size:10px;color:#475569;font-family:ui-monospace,monospace;word-break:break-all;';
  details.appendChild(relEl);
  const readyLabel = document.createElement('label');
  readyLabel.className = 'ov-toggle';
  readyLabel.style.cssText = 'margin:2px 0 4px;font-weight:600;';
  const readyCb = document.createElement('input');
  readyCb.type = 'checkbox';
  readyCb.id = 'ov-diag-readiness-card';
  readyCb.checked = false;
  const readyTx = document.createElement('span');
  readyTx.textContent = 'Engineering Readiness';
  readyLabel.appendChild(readyCb);
  readyLabel.appendChild(readyTx);
  details.appendChild(readyLabel);
  const readyCard = document.createElement('div');
  readyCard.id = 'eng-diag-readiness-card';
  readyCard.style.cssText = 'display:none;margin:2px 0 6px;padding:6px;border-radius:6px;background:rgba(241,245,249,0.92);border:1px solid rgba(148,163,184,0.4);font-size:10px;color:#334155;line-height:1.4;overflow-wrap:anywhere;';
  details.appendChild(readyCard);
  let readinessLoaded = false;
  async function loadEngineeringReadinessCard() {
    if (readinessLoaded) return;
    readinessLoaded = true;
    readyCard.textContent = 'Loading readiness dashboard…';
    try {
      const resp = await fetch(apiUrl('api/river-atlas/engineering-dashboard'), { cache: 'no-cache' });
      if (!resp.ok) {
        readyCard.textContent = `Readiness dashboard unavailable (HTTP ${resp.status})`;
        return;
      }
      const d = await resp.json();
      const esc = (v) => _escAtlas(v === null || v === undefined || v === '' ? 'n/a' : String(v));
      const hd = d.hydraulic_diagnostics || {};
      const nc = d.numerical_convergence || {};
      const convMap = nc.conv_600h_status || {};
      const convKeys = Object.keys(convMap);
      const convOk = convKeys.filter((k) => String(convMap[k]).startsWith('evaluated')).length;
      const go = d.gauge_observability || {};
      const sq = d.spatial_qpf || {};
      const pa = d.prospective_archive || {};
      const covPct = Number.isFinite(Number(pa.independently_verified_forecast_coverage))
        ? `${(Number(pa.independently_verified_forecast_coverage) * 100).toFixed(1)}%`
        : 'n/a';
      const o1Res = Number.isFinite(Number(hd.o1_max_indep_residual_m3))
        ? `${Number(hd.o1_max_indep_residual_m3).toFixed(1)} m³`
        : 'n/a';
      const o3Res = Number.isFinite(Number(hd.o3_max_indep_residual_m3))
        ? `${Number(hd.o3_max_indep_residual_m3).toFixed(1)} m³`
        : 'n/a';
      const qpfErr = Number.isFinite(Number(sq.csr_max_rel_vol_err))
        ? Number(sq.csr_max_rel_vol_err).toExponential(2)
        : 'n/a';
      const o4Keys = Object.keys(go.o4_operational_checkpoint || {});
      readyCard.innerHTML = [
        `<div><b>Release</b>: ${esc(d.release_id)}</div>`,
        `<div><b>Schema</b>: ${esc(d.schema_version)}</div>`,
        `<div><b>600h Conv</b>: ${convOk}/${convKeys.length || 0} evaluated</div>`,
        `<div><b>Residuals</b>: O1 ${esc(o1Res)}, O3 ${esc(o3Res)}</div>`,
        `<div><b>Gauges</b>: ${esc(go.total_gauges)} total · ${esc(go.eligible_for_public_forecast)} public (${esc(go.public_requires_class)})</div>`,
        `<div><b>O4 Ckpt</b>: ${o4Keys.length ? `${o4Keys.length} entries` : 'unavailable'}</div>`,
        `<div><b>Spatial QPF</b>: hist ${esc(sq.historical_f1_available_events)} · live ${esc(sq.prospective_spatial_qpf_records_archived)} (err ${esc(qpfErr)})</div>`,
        `<div><b>Prospective</b>: ${esc(pa.completed_cycles)} cycles · ${esc(pa.elapsed_coverage_hours)}h · ${esc(covPct)} verified (${esc(pa.distinct_storm_events)} events)</div>`,
      ].join('');
    } catch (_) {
      readyCard.textContent = 'Readiness dashboard fetch failed.';
    }
  }
  readyCb.addEventListener('change', () => {
    readyCard.style.display = readyCb.checked ? 'block' : 'none';
    if (readyCb.checked) loadEngineeringReadinessCard();
  });
  async function loadDiagnosticReleaseInfo() {
    if (diagnosticLayerState.releaseFetched) return;
    diagnosticLayerState.releaseFetched = true;
    try {
      const resp = await fetch(apiUrl('mcp'), {
        method: 'POST',
        headers: { 'Content-Type': 'application/json', Accept: 'application/json, text/event-stream' },
        body: JSON.stringify({ jsonrpc: '2.0', id: 1, method: 'tools/call', params: { name: 'get_system_status', arguments: {} } }),
      });
      if (!resp.ok) {
        relEl.textContent = 'Release: unavailable';
        return;
      }
      const rpc = await resp.json();
      const payload = JSON.parse(rpc?.result?.content?.[0]?.text || '{}');
      const tm = (payload.subsystems || []).find((s) => s.id === 'terrain_manifest');
      if (!tm) {
        relEl.textContent = 'Release: legacy layout';
        return;
      }
      const rid = tm.release_id || tm.graph_revision || 'flat';
      const ok = tm.integrity_ok === false ? `degraded (${tm.degraded_reason || 'check failed'})` : 'hash ok';
      relEl.textContent = `Release: ${rid} (${ok})`;
    } catch (_) {
      relEl.textContent = 'Release: unavailable';
    }
  }
  details.addEventListener('toggle', () => {
    if (details.open) loadDiagnosticReleaseInfo();
  });
  for (const spec of DIAGNOSTIC_PMTILES_SPECS) {
    const label = document.createElement('label');
    label.className = 'ov-toggle';
    label.style.marginTop = '3px';
    const cb = document.createElement('input');
    cb.type = 'checkbox';
    cb.id = spec.checkboxId;
    cb.checked = false;
    const sw = document.createElement('span');
    sw.style.cssText = `display:inline-block;width:9px;height:9px;border-radius:2px;background:${spec.color};flex:0 0 9px;`;
    const tx = document.createElement('span');
    tx.textContent = spec.label;
    label.appendChild(cb);
    label.appendChild(sw);
    label.appendChild(tx);
    details.appendChild(label);
    cb.addEventListener('change', async () => {
      diagnosticLayerState.enabled[spec.key] = cb.checked;
      if (cb.checked) {
        const rec = await ensureDiagnosticPmtilesLoaded(spec);
        if (!rec) {
          cb.checked = false;
          cb.disabled = true;
          tx.textContent = `${spec.label} (unavailable)`;
          diagnosticLayerState.enabled[spec.key] = false;
          return;
        }
      }
      // Toggle visibility across all created sublayers for this diagnostic spec
      const st = map?.getStyle();
      if (st && Array.isArray(st.layers)) {
        for (const l of st.layers) {
          if (l.id && ((spec.lineLayerId && l.id === spec.lineLayerId) || (spec.pointLayerId && l.id === spec.pointLayerId))) {
            try { map.setLayoutProperty(l.id, 'visibility', cb.checked ? 'visible' : 'none'); } catch (_) {}
          }
        }
      }
      if (cb.checked) applyActiveDiagnosticLayers();
    });
  }
  anchorEl.parentElement.appendChild(details);
}

async function probeAtlasCatchmentsPmtiles() {
  try {
    const catchUrl = new URL(apiUrl('api/v1/atlas/catchments.pmtiles'), window.location.href).href;
    const headResp = await fetch(catchUrl, { method: 'HEAD', cache: 'no-cache' });
    if (!headResp.ok || typeof DecompressionStream !== 'function') return;
    ensurePmtilesProtocolRegistered();
    const arch = createPmtilesArchive(catchUrl);
    const hdr = await arch.getHeader();
    atlasHydroState.pmtilesArchives.set(catchUrl, arch);
    atlasHydroState.catchmentsPmtilesUrl = catchUrl;
    atlasHydroState.catchmentsMinZoom = hdr.minZoom;
    atlasHydroState.catchmentsMaxZoom = hdr.maxZoom;
    if (layersReady && map && map.getStyle()) {
      applyAtlasHydroLayers();
    }
  } catch (_) {}
}

async function loadAtlasHydro() {
  if (atlasHydroState.loaded || atlasHydroState.loading) return;
  atlasHydroState.loading = true;
  try {
    // 1. Prefer HTTP Range-streamed PMTiles v3 vector tiles (no 9.6 MB GeoJSON download)
    const pmtilesUrl = new URL(apiUrl('api/v1/atlas/hydro.pmtiles'), window.location.href).href;
    let usePmtiles = false;
    try {
      const headResp = await fetch(pmtilesUrl, { method: 'HEAD', cache: 'no-cache' });
      if (headResp.ok && typeof DecompressionStream === 'function') {
        ensurePmtilesProtocolRegistered();
        const arch = createPmtilesArchive(pmtilesUrl);
        const hdr = await arch.getHeader();
        atlasHydroState.pmtilesArchives.set(pmtilesUrl, arch);
        atlasHydroState.pmtilesUrl = pmtilesUrl;
        atlasHydroState.pmtilesArchive = arch;
        atlasHydroState.pmtilesMinZoom = hdr.minZoom;
        atlasHydroState.pmtilesMaxZoom = hdr.maxZoom;
        atlasHydroState.mode = 'pmtiles';
        atlasHydroState.available = true;
        atlasHydroState.loaded = true;
        usePmtiles = true;
        if (layersReady && map && map.getStyle()) {
          applyAtlasHydroLayers();
        }
        probeAtlasCatchmentsPmtiles();
      }
    } catch (_) {
      usePmtiles = false;
    }
    if (usePmtiles) return;

    // 2. Fallback to GeoJSON when PMTiles is absent (BYOD deployments)
    const resp = await fetch(apiUrl('api/v1/atlas/hydro'));
    if (resp.status === 404 || !resp.ok) {
      atlasHydroState.loaded = true;
      atlasHydroState.available = false;
      return;
    }
    const geo = await resp.json();
    if (!geo || geo.type !== 'FeatureCollection' || !Array.isArray(geo.features) || geo.features.length === 0) {
      atlasHydroState.loaded = true;
      atlasHydroState.available = false;
      return;
    }
    atlasHydroState.mode = 'geojson';
    atlasHydroState.data = geo;
    atlasHydroState.corridorIndex = buildAtlasCorridorIndex(geo);
    atlasHydroState.available = true;
    atlasHydroState.loaded = true;
    if (layersReady && map && map.getStyle()) {
      applyAtlasHydroLayers();
    }
  } catch (_) {
    atlasHydroState.loaded = true;
    atlasHydroState.available = false;
  } finally {
    atlasHydroState.loading = false;
  }
}

function ensureMapLayers() {
  if (!map || !map.getStyle() || map.getSource('arus-particles')) return;
  const empty = { type: 'FeatureCollection', features: [] };
  const beforeLabels = findFirstLabelLayerId();
  const isDark = state.basemap !== 'topo';

  const isPres = document.documentElement.dataset.presentation === 'true';
  if (!map.getSource('arus-terrarium-dem')) {
    // Separate hillshade and 3D terrain DEM sources capped at maxzoom 12 to eliminate
    // MapLibre shared-source warnings and excessive aborted high-zoom S3 tile fetches.
    map.addSource('arus-terrarium-dem', {
      type: 'raster-dem',
      tiles: ['https://s3.amazonaws.com/elevation-tiles-prod/terrarium/{z}/{x}/{y}.png'],
      encoding: 'terrarium',
      tileSize: 256,
      maxzoom: 12,
    });
    map.addSource('arus-terrarium-hillshade', {
      type: 'raster-dem',
      tiles: ['https://s3.amazonaws.com/elevation-tiles-prod/terrarium/{z}/{x}/{y}.png'],
      encoding: 'terrarium',
      tileSize: 256,
      maxzoom: 12,
    });
    const beforeFlood = findFloodInsertBeforeId() || beforeLabels;
    map.addLayer(
      {
        id: 'arus-hillshade',
        type: 'hillshade',
        source: 'arus-terrarium-hillshade',
        paint: {
          'hillshade-exaggeration': isDark ? 0.25 : 0.32,
          'hillshade-shadow-color': isDark ? '#020617' : '#334155',
          'hillshade-highlight-color': isDark ? '#334155' : '#ffffff',
        },
      },
      beforeFlood,
    );
    // Keep crisp 2D hillshade relief in Live mode (avoids MapLibre v5 3D terrain-tile
    // seam clipping on wide regional ImageSource overlays, e.g. z=7 lat 2.811°N).
    if (state.is3D && !isPres && !state.boundaryGeoJson && state.profile !== 'public') {
      try { map.setTerrain({ source: 'arus-terrarium-dem', exaggeration: 1.35 }); } catch (_) {}
    } else {
      try { map.setTerrain(null); } catch (_) {}
    }
  }
  const showBox = !isPres && !state.boundaryGeoJson && ['pick', 'bund', 'pond'].includes(state.tool);
  map.addSource('arus-domain-box', { type: 'geojson', data: empty });
  map.addLayer(
    {
      id: 'arus-domain-outline',
      type: 'line',
      source: 'arus-domain-box',
      layout: { visibility: showBox ? 'visible' : 'none' },
      paint: {
        'line-color': isDark ? 'rgba(148, 163, 184, 0.5)' : 'rgba(15, 23, 42, 0.30)',
        'line-width': 1.2,
        'line-dasharray': [4, 3],
      },
    },
    beforeLabels,
  );

  map.addSource('arus-region-mask', { type: 'geojson', data: empty });
  map.addLayer(
    {
      id: 'arus-region-mask-fill',
      type: 'fill',
      source: 'arus-region-mask',
      paint: {
        'fill-color': isDark ? '#020617' : '#0f172a',
        'fill-opacity': isDark ? 0.32 : 0.10,
      },
    },
    beforeLabels,
  );

  map.addSource('arus-region-boundary', { type: 'geojson', data: empty });
  map.addLayer(
    {
      id: 'arus-region-outline',
      type: 'line',
      source: 'arus-region-boundary',
      paint: {
        'line-color': isDark ? '#38bdf8' : '#0284c7',
        'line-width': 2.2,
        'line-opacity': 0.85,
      },
    },
    beforeLabels,
  );

  // Place hover boundary ABOVE region mask so adjacent states stay bright on hover
  map.addSource('arus-hover-boundary', { type: 'geojson', data: empty });
  map.addLayer(
    {
      id: 'arus-hover-fill',
      type: 'fill',
      source: 'arus-hover-boundary',
      paint: { 'fill-color': '#0284c7', 'fill-opacity': 0.12 },
    },
    beforeLabels,
  );
  map.addLayer(
    {
      id: 'arus-hover-line',
      type: 'line',
      source: 'arus-hover-boundary',
      paint: {
        'line-color': '#0284c7',
        'line-width': 2.0,
        'line-opacity': 0.72,
        'line-dasharray': [3, 2],
      },
    },
    beforeLabels,
  );

  // Emerald river channels above flood water but beneath highway bridges and buildings
  const style = map.getStyle();
  const vecSourceId = style && style.sources
    ? Object.keys(style.sources).find((k) => style.sources[k].type === 'vector')
    : null;
  if (vecSourceId) {
    const riverAnchor = findFloodInsertBeforeId() || beforeLabels;
    map.addLayer(
      {
        id: 'arus-river-halo',
        type: 'line',
        source: vecSourceId,
        'source-layer': 'waterway',
        filter: ['in', ['get', 'class'], ['literal', ['river', 'canal']]],
        paint: {
          'line-color': isDark ? 'rgba(15, 23, 42, 0.55)' : 'rgba(255, 255, 255, 0.58)',
          'line-width': ['interpolate', ['linear'], ['zoom'], 8, 1.5, 12, 2.3, 15, 3.3],
        },
        layout: { 'line-cap': 'round', 'line-join': 'round' },
      },
      riverAnchor,
    );
    map.addLayer(
      {
        id: 'arus-river-line',
        type: 'line',
        source: vecSourceId,
        'source-layer': 'waterway',
        filter: ['in', ['get', 'class'], ['literal', ['river', 'canal']]],
        paint: {
          'line-color': isDark ? '#38bdf8' : '#7dd3fc',
          'line-width': ['interpolate', ['linear'], ['zoom'], 6, 0.9, 8, 1.2, 12, 1.6, 15, 2.2],
          'line-opacity': Math.min(0.6, state.displayPrefs.riverOpacity ?? 0.55),
        },
        layout: { 'line-cap': 'round', 'line-join': 'round' },
      },
      riverAnchor,
    );
  }

  map.addSource('arus-particles', { type: 'geojson', data: empty });
  map.addLayer(
    {
      id: 'arus-particles-line',
      type: 'line',
      source: 'arus-particles',
      paint: {
        'line-color': ['get', 'color'],
        'line-width': 1.8,
        'line-opacity': ['get', 'opacity'],
      },
      layout: { 'line-cap': 'round' },
    },
    beforeLabels,
  );

  map.addSource('arus-iv-polys', { type: 'geojson', data: empty });
  map.addLayer({
    id: 'arus-iv-fill',
    type: 'fill',
    source: 'arus-iv-polys',
    paint: {
      'fill-color': ['get', 'color'],
      'fill-opacity': 0.38,
    },
  });
  map.addLayer({
    id: 'arus-iv-stroke',
    type: 'line',
    source: 'arus-iv-polys',
    paint: {
      'line-color': ['get', 'color'],
      'line-width': 1.6,
    },
  });

  map.addSource('arus-xsec', { type: 'geojson', data: empty });
  map.addLayer({
    id: 'arus-xsec-line',
    type: 'line',
    source: 'arus-xsec',
    paint: {
      'line-color': isDark ? '#f8fafc' : '#0f172a',
      'line-width': 2.5,
      'line-dasharray': [3, 2],
    },
  });

  map.addSource('arus-flood-pins', { type: 'geojson', data: empty });
  map.addLayer({
    id: 'arus-flood-pins-circle',
    type: 'circle',
    source: 'arus-flood-pins',
    paint: {
      'circle-radius': 8,
      'circle-color': '#0284c7',
      'circle-stroke-width': 2.2,
      'circle-stroke-color': '#ffffff',
    },
  });
  map.addLayer({
    id: 'arus-flood-pins-label',
    type: 'symbol',
    source: 'arus-flood-pins',
    layout: {
      'text-field': ['get', 'label'],
      'text-size': 11,
      'text-font': ['Noto Sans Bold'],
      'text-offset': [0, -1.35],
      'text-anchor': 'bottom',
      'text-allow-overlap': true,
    },
    paint: {
      'text-color': isDark ? '#f8fafc' : '#0f172a',
      'text-halo-color': isDark ? '#0f172a' : '#ffffff',
      'text-halo-width': 1.5,
    },
  });

function registerTideMarkerIcons(targetMap) {
  const states = [
    ['normal', '#0f766e'],
    ['high', '#d97706'],
  ];
  const trends = ['steady', 'up', 'down'];
  for (const [level, bg] of states) {
    for (const trend of trends) {
      const id = `arus-tide-${trend}-${level}`;
      if (targetMap.hasImage(id)) continue;
      const size = 48;
      const c = document.createElement('canvas');
      c.width = size;
      c.height = size;
      const ctx = c.getContext('2d');

      // Rounded ocean badge
      const rx = 6;
      const ry = 10;
      const rw = 34;
      const rh = 28;
      const rad = 8;
      ctx.beginPath();
      ctx.moveTo(rx + rad, ry);
      ctx.lineTo(rx + rw - rad, ry);
      ctx.quadraticCurveTo(rx + rw, ry, rx + rw, ry + rad);
      ctx.lineTo(rx + rw, ry + rh - rad);
      ctx.quadraticCurveTo(rx + rw, ry + rh, rx + rw - rad, ry + rh);
      ctx.lineTo(rx + rad, ry + rh);
      ctx.quadraticCurveTo(rx, ry + rh, rx, ry + rh - rad);
      ctx.lineTo(rx, ry + rad);
      ctx.quadraticCurveTo(rx, ry, rx + rad, ry);
      ctx.closePath();
      ctx.fillStyle = bg;
      ctx.fill();
      ctx.lineWidth = 3;
      ctx.strokeStyle = '#ffffff';
      ctx.stroke();

      // Two crisp white wave lines inside badge
      ctx.strokeStyle = '#ffffff';
      ctx.lineWidth = 2.6;
      ctx.lineCap = 'round';
      for (const wy of [21, 29]) {
        ctx.beginPath();
        ctx.moveTo(13, wy);
        ctx.bezierCurveTo(17, wy - 4, 21, wy + 4, 25, wy);
        ctx.bezierCurveTo(28, wy - 3, 31, wy + 2, 33, wy);
        ctx.stroke();
      }

      // Superscript trend pill (top-right corner: chevron up, chevron down, or dash)
      ctx.beginPath();
      ctx.arc(38, 12, 8.5, 0, Math.PI * 2);
      ctx.fillStyle = '#0f172a';
      ctx.fill();
      ctx.lineWidth = 2;
      ctx.strokeStyle = '#ffffff';
      ctx.stroke();

      ctx.strokeStyle = '#ffffff';
      ctx.lineWidth = 2.4;
      ctx.lineCap = 'round';
      ctx.lineJoin = 'round';
      ctx.beginPath();
      if (trend === 'up') {
        ctx.moveTo(34.5, 13.8);
        ctx.lineTo(38, 9.8);
        ctx.lineTo(41.5, 13.8);
      } else if (trend === 'down') {
        ctx.moveTo(34.5, 10.2);
        ctx.lineTo(38, 14.2);
        ctx.lineTo(41.5, 10.2);
      } else {
        ctx.moveTo(34.5, 12);
        ctx.lineTo(41.5, 12);
      }
      ctx.stroke();

      const img = ctx.getImageData(0, 0, size, size);
      targetMap.addImage(id, img, { pixelRatio: 2 });
    }
  }
}

  map.addSource('arus-hotspots', { type: 'geojson', data: empty });
  registerTideMarkerIcons(map);
  map.addLayer({
    id: 'arus-hotspots-circle',
    type: 'circle',
    source: 'arus-hotspots',
    filter: ['!=', ['get', 'kind'], 'tide'],
    paint: {
      'circle-radius': 6,
      'circle-color': ['get', 'color'],
      'circle-stroke-color': '#ffffff',
      'circle-stroke-width': 2,
    },
  });
  try {
    map.addLayer({
      id: 'arus-hotspots-label',
      type: 'symbol',
      source: 'arus-hotspots',
      filter: ['!=', ['get', 'kind'], 'tide'],
      layout: {
        'text-field': ['get', 'name'],
        'text-size': 11,
        'text-font': ['Noto Sans Bold'],
        'text-offset': [0, -1.15],
        'text-anchor': 'bottom',
        'text-allow-overlap': true,
      },
      paint: {
        'text-color': '#0f172a',
        'text-halo-color': 'rgba(255,255,255,0.95)',
        'text-halo-width': 2.0,
      },
    });
  } catch (_) {}
  map.addLayer({
    id: 'arus-hotspots-tide',
    type: 'symbol',
    source: 'arus-hotspots',
    filter: ['==', ['get', 'kind'], 'tide'],
    layout: {
      'icon-image': ['get', 'icon'],
      'icon-allow-overlap': true,
      'icon-ignore-placement': true,
    },
  });

  layersReady = true;
  applyPendingFocusIfReady();
  applyUrlOverlayIfReady();
}

const URL_ANN_PALETTE = {
  red: '#ef4444',
  amber: '#f59e0b',
  blue: '#3b82f6',
  green: '#22c55e',
  purple: '#a855f7',
};

function sanitizeUrlAnnColor(raw) {
  if (typeof raw !== 'string') return '#ef4444';
  const s = raw.trim().toLowerCase();
  if (URL_ANN_PALETTE[s]) return URL_ANN_PALETTE[s];
  if (/^#[0-9a-f]{6}$/.test(s)) return s;
  return '#ef4444';
}

function sanitizeUrlAnnLabel(raw) {
  if (typeof raw !== 'string') return '';
  return raw.replace(/[\u0000-\u001f\u007f]/g, ' ').trim().slice(0, 60);
}

function decodeBase64UrlJson(encoded) {
  if (typeof encoded !== 'string' || encoded.length === 0 || encoded.length > 4096) return null;
  try {
    const b64 = encoded.replace(/-/g, '+').replace(/_/g, '/');
    const pad = b64.length % 4 === 0 ? '' : '='.repeat(4 - (b64.length % 4));
    const bin = atob(b64 + pad);
    const bytes = new Uint8Array(bin.length);
    for (let i = 0; i < bin.length; i += 1) bytes[i] = bin.charCodeAt(i);
    const text = new TextDecoder().decode(bytes);
    const parsed = JSON.parse(text);
    return Array.isArray(parsed) ? parsed.slice(0, 12) : null;
  } catch (_) {
    return null;
  }
}

function makeCircleRing(lat, lon, radiusKm, steps = 36) {
  const ring = [];
  const latRad = (lat * Math.PI) / 180;
  const dLat = radiusKm / 111.32;
  const dLon = radiusKm / (111.32 * Math.max(0.1, Math.cos(latRad)));
  for (let i = 0; i <= steps; i += 1) {
    const theta = (i / steps) * 2 * Math.PI;
    ring.push([lon + dLon * Math.cos(theta), lat + dLat * Math.sin(theta)]);
  }
  return ring;
}

function applyUrlOverlayIfReady() {
  if (!map || !layersReady || !state.urlOverlay) return;
  const { layers, timeUtc, annotations } = state.urlOverlay;

  // Apply requested live layer subset when provided in URL (?layers=...)
  if (Array.isArray(layers) && layers.length) {
    const wanted = new Set(layers);
    const layerGroups = {
      flood: ['arus-flood'],
      alerts: ['arus-alerts', 'arus-alert-'],
      rain_wind: ['arus-wx', 'arus-rain', 'arus-wind', 'arus-radar'],
      rivers: ['arus-hotspots-river', 'arus-waterlevel'],
      shelters: ['arus-shelter'],
      channels: ['arus-channel', 'arus-river-channel'],
      synoptic: ['arus-synoptic'],
    };
    try {
      const styleLayers = map.getStyle()?.layers || [];
      for (const sl of styleLayers) {
        for (const [groupKey, prefixes] of Object.entries(layerGroups)) {
          if (prefixes.some((p) => sl.id.startsWith(p))) {
            map.setLayoutProperty(sl.id, 'visibility', wanted.has(groupKey) ? 'visible' : 'none');
            break;
          }
        }
      }
    } catch (_) {}
  }

  // Apply target timestamp (?t=...) if frames are loaded; clamp & display read-only badge when out of range
  if (typeof timeUtc === 'string' && timeUtc) {
    const targetMs = Date.parse(timeUtc);
    if (Number.isFinite(targetMs) && Array.isArray(state.frames) && state.frames.length) {
      let bestIdx = 0;
      let bestDiff = Infinity;
      let minMs = Infinity;
      let maxMs = -Infinity;
      for (let i = 0; i < state.frames.length; i += 1) {
        const fMs = Date.parse(state.frames[i]?.valid_utc || '');
        if (!Number.isFinite(fMs)) continue;
        if (fMs < minMs) minMs = fMs;
        if (fMs > maxMs) maxMs = fMs;
        const diff = Math.abs(fMs - targetMs);
        if (diff < bestDiff) {
          bestDiff = diff;
          bestIdx = i;
        }
      }
      if (bestDiff < Infinity) {
        state.frameIdx = bestIdx;
        const scrubber = $('scrubber');
        if (scrubber) scrubber.value = String(bestIdx);
        if ((targetMs < minMs || targetMs > maxMs) && !document.getElementById('arus-url-time-badge')) {
          const badge = document.createElement('div');
          badge.id = 'arus-url-time-badge';
          badge.style.cssText = 'position:fixed;bottom:14px;right:14px;z-index:20;background:rgba(15,23,42,0.88);color:#fde68a;font-size:12px;padding:6px 10px;border-radius:6px;pointer-events:none;';
          badge.textContent = `Requested time ${timeUtc} clamped to nearest frame`;
          document.body.appendChild(badge);
        }
      }
    }
  }

  if (!Array.isArray(annotations) || !annotations.length) return;
  const features = [];
  for (const item of annotations) {
    if (!item || typeof item !== 'object') continue;
    const color = sanitizeUrlAnnColor(item.color);
    const label = sanitizeUrlAnnLabel(item.label);
    if (item.type === 'circle') {
      const lat = Number(item.lat), lon = Number(item.lon), r = Number(item.radius_km);
      if (!Number.isFinite(lat) || !Number.isFinite(lon) || !Number.isFinite(r) || r <= 0 || r > 250) continue;
      features.push({
        type: 'Feature',
        properties: { kind: 'circle', color },
        geometry: { type: 'Polygon', coordinates: [makeCircleRing(lat, lon, r)] },
      });
      if (label) {
        features.push({
          type: 'Feature',
          properties: { kind: 'label', color, label },
          geometry: { type: 'Point', coordinates: [lon, lat] },
        });
      }
    } else if (item.type === 'pin') {
      const lat = Number(item.lat), lon = Number(item.lon);
      if (!Number.isFinite(lat) || !Number.isFinite(lon)) continue;
      features.push({
        type: 'Feature',
        properties: { kind: 'pin', color, label },
        geometry: { type: 'Point', coordinates: [lon, lat] },
      });
    } else if (item.type === 'arrow') {
      const fla = Number(item.from_lat), flo = Number(item.from_lon);
      const tla = Number(item.to_lat), tlo = Number(item.to_lon);
      if (![fla, flo, tla, tlo].every(Number.isFinite)) continue;
      features.push({
        type: 'Feature',
        properties: { kind: 'arrow', color },
        geometry: { type: 'LineString', coordinates: [[flo, fla], [tlo, tla]] },
      });
      features.push({
        type: 'Feature',
        properties: { kind: 'pin', color, label },
        geometry: { type: 'Point', coordinates: [tlo, tla] },
      });
    }
  }
  const fc = { type: 'FeatureCollection', features };
  if (map.getSource('arus-url-annotations')) {
    map.getSource('arus-url-annotations').setData(fc);
    return;
  }
  map.addSource('arus-url-annotations', { type: 'geojson', data: fc });
  map.addLayer({
    id: 'arus-url-ann-fill',
    type: 'fill',
    source: 'arus-url-annotations',
    filter: ['==', ['get', 'kind'], 'circle'],
    paint: { 'fill-color': ['get', 'color'], 'fill-opacity': 0.16 },
  });
  map.addLayer({
    id: 'arus-url-ann-line',
    type: 'line',
    source: 'arus-url-annotations',
    filter: ['in', ['get', 'kind'], ['literal', ['circle', 'arrow']]],
    paint: { 'line-color': ['get', 'color'], 'line-width': 2.5, 'line-opacity': 0.9 },
  });
  map.addLayer({
    id: 'arus-url-ann-point',
    type: 'circle',
    source: 'arus-url-annotations',
    filter: ['==', ['get', 'kind'], 'pin'],
    paint: {
      'circle-radius': 6,
      'circle-color': ['get', 'color'],
      'circle-stroke-color': '#ffffff',
      'circle-stroke-width': 2,
    },
  });
  map.addLayer({
    id: 'arus-url-ann-label',
    type: 'symbol',
    source: 'arus-url-annotations',
    filter: ['all', ['==', ['geometry-type'], 'Point'], ['!=', ['get', 'label'], '']],
    layout: {
      'text-field': ['get', 'label'],
      'text-size': 12,
      'text-offset': [0, 1.3],
      'text-anchor': 'top',
      'text-allow-overlap': true,
    },
    paint: {
      'text-color': '#ffffff',
      'text-halo-color': '#0f172a',
      'text-halo-width': 1.5,
    },
  });
}

function updateDomainOutline(bounds) {
  if (!map || !layersReady) return;
  const isPres = document.documentElement.dataset.presentation === 'true';
  if (map.getLayer('arus-domain-outline')) {
    const showBox = !isPres && !state.boundaryGeoJson && ['pick', 'bund', 'pond'].includes(state.tool);
    map.setLayoutProperty(
      'arus-domain-outline',
      'visibility',
      showBox ? 'visible' : 'none',
    );
  }
  const [minLon, minLat, maxLon, maxLat] = bounds;
  map.getSource('arus-domain-box').setData({
    type: 'Feature',
    geometry: {
      type: 'Polygon',
      coordinates: [[[minLon, minLat], [maxLon, minLat], [maxLon, maxLat], [minLon, maxLat], [minLon, minLat]]],
    },
  });
  if (state.boundaryGeoJson) applyRegionBoundary();
}

let pendingFocusApplied = false;
function applyPendingFocusIfReady() {
  if (pendingFocusApplied || !map || !layersReady || !state.catalogBoundaries.length || state.boundaryGeoJson) return;
  const focusParam = new URLSearchParams(window.location.search).get('focus');
  if (!focusParam) return;
  const target = focusParam.trim().toLowerCase();
  const hit = state.catalogBoundaries.find((b) =>
    b.name.toLowerCase() === target
    || (b.name === 'Malacca' && target === 'melaka'),
  );
  if (hit) {
    pendingFocusApplied = true;
    const qsNow = new URLSearchParams(window.location.search);
    const keepCamera = qsNow.has('lat') && qsNow.has('lon');
    activateCatalogBoundary(hit, { fitView: !keepCamera });
  }
}

function clearBoundaryFocus() {
  if (!state.boundaryGeoJson) return;
  state.boundaryVersion = (state.boundaryVersion || 0) + 1;
  state.boundaryGeoJson = null;
  state.boundaryGrid = null;
  state.boundaryCellMask = null;
  state.boundaryBounds = null;
  state.activeBoundaryName = null;
  const empty = { type: 'FeatureCollection', features: [] };
  if (map && layersReady) {
    const bSrc = map.getSource('arus-region-boundary');
    const mSrc = map.getSource('arus-region-mask');
    const hSrc = map.getSource('arus-hover-boundary');
    if (bSrc) bSrc.setData(empty);
    if (mSrc) mSrc.setData(empty);
    if (hSrc) hSrc.setData(empty);
  }
  state.hoveredBoundary = null;
  $('focus-chip')?.classList.add('hidden');
  renderFloodCanvas(true);
  updateLiveMetrics();
}

function pointInRing(lon, lat, ring) {
  let inside = false;
  for (let i = 0, j = ring.length - 1; i < ring.length; j = i++) {
    const xi = ring[i][0], yi = ring[i][1];
    const xj = ring[j][0], yj = ring[j][1];
    const intersect = ((yi > lat) !== (yj > lat)) && (lon < ((xj - xi) * (lat - yi)) / ((yj - yi) || 1e-12) + xi);
    if (intersect) inside = !inside;
  }
  return inside;
}

function pointInGeoGeom(lon, lat, geom) {
  if (!geom) return false;
  if (geom.type === 'Polygon') {
    if (!pointInRing(lon, lat, geom.coordinates[0])) return false;
    for (let k = 1; k < geom.coordinates.length; k++) {
      if (pointInRing(lon, lat, geom.coordinates[k])) return false;
    }
    return true;
  }
  if (geom.type === 'MultiPolygon') {
    for (const poly of geom.coordinates) {
      if (!poly?.[0]) continue;
      if (pointInRing(lon, lat, poly[0])) {
        let inHole = false;
        for (let k = 1; k < poly.length; k++) {
          if (pointInRing(lon, lat, poly[k])) { inHole = true; break; }
        }
        if (!inHole) return true;
      }
    }
  }
  return false;
}

async function fetchCatalogBoundaries() {
  try {
    const resp = await fetch(apiUrl('api/v1/boundaries'));
    if (!resp.ok) return;
    const fc = await resp.json();
    const feats = Array.isArray(fc?.features) ? fc.features : [];
    const items = [];
    for (const f of feats) {
      const geom = f?.geometry;
      if (!geom || (geom.type !== 'Polygon' && geom.type !== 'MultiPolygon')) continue;
      const name = String(f.properties?.shapeName || f.properties?.name || '').trim();
      if (!name) continue;
      let minLon = Infinity, minLat = Infinity, maxLon = -Infinity, maxLat = -Infinity;
      const scan = (ring) => {
        for (const pt of ring) {
          if (pt[0] < minLon) minLon = pt[0];
          if (pt[0] > maxLon) maxLon = pt[0];
          if (pt[1] < minLat) minLat = pt[1];
          if (pt[1] > maxLat) maxLat = pt[1];
        }
      };
      if (geom.type === 'Polygon') scan(geom.coordinates[0]);
      else for (const poly of geom.coordinates) if (poly?.[0]) scan(poly[0]);
      if (!Number.isFinite(minLon)) continue;
      const area = (maxLon - minLon) * (maxLat - minLat);
      items.push({ name, geom, bbox: [minLon, minLat, maxLon, maxLat], area });
    }
    // Smallest enclosing boundary wins (e.g. Putrajaya < Kuala Lumpur < Selangor)
    items.sort((a, b) => a.area - b.area);
    state.catalogBoundaries = items;
    applyPendingFocusIfReady();
  } catch (_) {}
}

function findEnclosingCatalogBoundary(lon, lat) {
  for (const b of state.catalogBoundaries) {
    const [minLon, minLat, maxLon, maxLat] = b.bbox;
    if (lon < minLon || lon > maxLon || lat < minLat || lat > maxLat) continue;
    if (pointInGeoGeom(lon, lat, b.geom)) return b;
  }
  return null;
}

function updateHoverBoundary(lon, lat) {
  if (!map || !layersReady || state.profile !== 'public' || !state.catalogBoundaries.length) return;
  const hSrc = map.getSource('arus-hover-boundary');
  if (!hSrc) return;
  const hit = findEnclosingCatalogBoundary(lon, lat);
  // Highlight when hovering a DIFFERENT boundary while a focus is active, OR any state when zoomed out (< 9.5)
  const shouldHighlight = hit && (
    (state.boundaryGeoJson && hit.name.toLowerCase() !== String(state.activeBoundaryName || '').toLowerCase())
    || (!state.boundaryGeoJson && map.getZoom() < 9.5)
  );
  if (shouldHighlight) {
    if (state.hoveredBoundary?.name !== hit.name) {
      state.hoveredBoundary = hit;
      hSrc.setData({ type: 'Feature', geometry: hit.geom, properties: { name: hit.name } });
      map.getCanvas().style.cursor = 'pointer';
    }
  } else if (state.hoveredBoundary) {
    state.hoveredBoundary = null;
    hSrc.setData({ type: 'FeatureCollection', features: [] });
    map.getCanvas().style.cursor = '';
  }
}

async function activateCatalogBoundary(b, opts = {}) {
  if (!b || !b.geom) return;
  const fitView = opts.fitView !== false;
  state.hoveredBoundary = null;
  if (map && layersReady) {
    const hSrc = map.getSource('arus-hover-boundary');
    if (hSrc) hSrc.setData({ type: 'FeatureCollection', features: [] });
    map.getCanvas().style.cursor = '';
  }
  state.activeBoundaryName = b.name;
  // Sync preset dropdown if a matching preset exists
  const matchedPreset = PRESETS.find((p) =>
    p.name.toLowerCase() === b.name.toLowerCase()
    || (b.name === 'Malacca' && p.name.toLowerCase() === 'melaka'),
  );
  if (matchedPreset && $('preset-select')) $('preset-select').value = matchedPreset.id;
  clearLivePin();
  applyBoundaryGeometry(b.geom, false, { fitView });
  if (matchedPreset?.liveBasin) {
    await tryLoadPrecomputedLive(matchedPreset.liveBasin);
  }
  renderFloodCanvas(true);
  updateLiveMetrics();
}

function applyRegionBoundary() {
  if (!map || !layersReady || !state.boundaryGeoJson) return;
  const geom = state.boundaryGeoJson;
  // Compute tight bounding box for pan-out auto-clear & show Focus chip
  let bMinLon = Infinity, bMinLat = Infinity, bMaxLon = -Infinity, bMaxLat = -Infinity;
  const scanRing = (ring) => {
    for (const pt of ring) {
      if (pt[0] < bMinLon) bMinLon = pt[0];
      if (pt[0] > bMaxLon) bMaxLon = pt[0];
      if (pt[1] < bMinLat) bMinLat = pt[1];
      if (pt[1] > bMaxLat) bMaxLat = pt[1];
    }
  };
  if (geom.type === 'Polygon' && Array.isArray(geom.coordinates?.[0])) {
    scanRing(geom.coordinates[0]);
  } else if (geom.type === 'MultiPolygon' && Array.isArray(geom.coordinates)) {
    for (const poly of geom.coordinates) {
      if (Array.isArray(poly?.[0])) scanRing(poly[0]);
    }
  }
  if (Number.isFinite(bMinLon)) {
    state.boundaryBounds = [bMinLon, bMinLat, bMaxLon, bMaxLat];
  }
  const focusLabel = state.activeBoundaryName
    || $('preset-select')?.selectedOptions?.[0]?.textContent?.trim()
    || $('coord-search')?.value?.trim()
    || 'Selected Area';
  state.activeBoundaryName = focusLabel;
  if ($('focus-chip-text')) $('focus-chip-text').textContent = `Focus: ${focusLabel}`;
  $('focus-chip')?.classList.remove('hidden');
  const bSrc = map.getSource('arus-region-boundary');
  const mSrc = map.getSource('arus-region-mask');
  if (bSrc) bSrc.setData({ type: 'Feature', geometry: geom, properties: {} });
  if (mSrc) {
    const worldRing = [[-180, -85], [180, -85], [180, 85], [-180, 85], [-180, -85]];
    const holes = [];
    if (geom.type === 'Polygon' && Array.isArray(geom.coordinates?.[0])) {
      holes.push(geom.coordinates[0]);
    } else if (geom.type === 'MultiPolygon' && Array.isArray(geom.coordinates)) {
      for (const poly of geom.coordinates) {
        if (Array.isArray(poly?.[0])) holes.push(poly[0]);
      }
    }
    if (holes.length > 0) {
      mSrc.setData({
        type: 'Feature',
        geometry: { type: 'Polygon', coordinates: [worldRing, ...holes] },
        properties: {},
      });
    }
  }
  if (map.getLayer('arus-domain-outline')) {
    map.setLayoutProperty('arus-domain-outline', 'visibility', 'none');
  }
}

function computeGeomBbox(geom) {
  let minLon = Infinity;
  let minLat = Infinity;
  let maxLon = -Infinity;
  let maxLat = -Infinity;
  const walk = (arr) => {
    if (!Array.isArray(arr)) return;
    if (typeof arr[0] === 'number' && typeof arr[1] === 'number') {
      if (arr[0] < minLon) minLon = arr[0];
      if (arr[0] > maxLon) maxLon = arr[0];
      if (arr[1] < minLat) minLat = arr[1];
      if (arr[1] > maxLat) maxLat = arr[1];
    } else {
      for (const item of arr) walk(item);
    }
  };
  walk(geom.coordinates);
  return [minLon, minLat, maxLon, maxLat];
}

function buildRadiusPolygon(lon, lat, radiusKm = 5.0, shape = 'hex') {
  const rMeters = Math.max(0.5, Math.min(50, Number(radiusKm) || 5.0)) * 1000.0;
  const mPerDegLat = 111320.0;
  const mPerDegLon = Math.max(10000.0, 111320.0 * Math.cos((lat * Math.PI) / 180));
  const sides = shape === 'circle' ? 48 : 6;
  const rotOffset = shape === 'circle' ? 0 : Math.PI / 6; // pointy-top hexagon
  const ring = [];
  for (let i = 0; i <= sides; i++) {
    const theta = rotOffset + (i / sides) * Math.PI * 2;
    const dx = Math.cos(theta) * rMeters;
    const dy = Math.sin(theta) * rMeters;
    ring.push([lon + dx / mPerDegLon, lat + dy / mPerDegLat]);
  }
  return { type: 'Polygon', coordinates: [ring] };
}

async function applyBoundaryGeometry(geom, runSim = true, opts = {}) {
  if (!geom || (geom.type !== 'Polygon' && geom.type !== 'MultiPolygon')) return false;
  state.boundaryVersion = (state.boundaryVersion || 0) + 1;
  state.boundaryGeoJson = geom;
  const [minLon, minLat, maxLon, maxLat] = computeGeomBbox(geom);
  const midLat = (minLat + maxLat) * 0.5;
  const midLon = (minLon + maxLon) * 0.5;
  const mPerDegLat = 111320.0;
  const mPerDegLon = Math.max(10000.0, 111320.0 * Math.cos((midLat * Math.PI) / 180));
  // Buffer the physics mesh by +28% (+14% per side) so cross-border upstream catchments
  // (e.g. Sg. Bernam headwaters in Perak, Sg. Langat in Negeri Sembilan) route naturally
  // into the selected administrative region while visual output stays clipped to the border.
  const spanXm = (maxLon - minLon) * mPerDegLon * 1.28;
  const spanYm = (maxLat - minLat) * mPerDegLat * 1.28;
  const aspect = Math.max(0.4, Math.min(2.5, spanXm / Math.max(1, spanYm)));
  const rows = Math.max(32, Math.min(72, Math.round(Math.sqrt(3600 / aspect))));
  const cols = Math.max(32, Math.min(72, Math.round(rows * aspect)));
  const dxM = Math.max(45.0, Math.min(2400.0, Math.max(spanXm / cols, spanYm / rows)));
  state.center = { lat: midLat, lon: midLon };
  state.boundaryGrid = { cols, rows, dxM };
  state.boundaryNeedsLandFit = dxM >= 300;
  state.cachedDem = null;
  if (map) { try { map.setTerrain(null); } catch (_) {} }
  clearLivePin();
  applyRegionBoundary();
  if (map && opts.fitView !== false) {
    map.stop();
    const vw = window.innerWidth || 1280;
    const vh = window.innerHeight || 800;
    map.fitBounds([[minLon, minLat], [maxLon, maxLat]], {
      padding: {
        top: Math.min(64, Math.round(vh * 0.12)),
        bottom: Math.min(78, Math.round(vh * 0.14)),
        left: Math.min(310, Math.round(vw * 0.24)),
        right: Math.min(235, Math.round(vw * 0.20)),
      },
      pitch: 0,
      bearing: 0,
      duration: 0,
    });
  }
  if (runSim) {
    await runSimulation(false);
  } else {
    rebuildBoundaryCellMask();
    renderFloodCanvas(true);
    updateLiveMetrics();
  }
  return true;
}

const NOMINATIM_CACHE_KEY = 'arus.nominatim.cache.v1';
const NOMINATIM_TTL_MS = 7 * 24 * 3600 * 1000;
const NOMINATIM_MAX_ITEM_BYTES = 32 * 1024;
const NOMINATIM_MAX_TOTAL_BYTES = 512 * 1024;
const nominatimMemCache = new Map();

function readNominatimCache(cacheKey) {
  const mem = nominatimMemCache.get(cacheKey);
  if (mem && Date.now() - mem.ts < NOMINATIM_TTL_MS) return mem.val;
  try {
    const store = JSON.parse(window.localStorage.getItem(NOMINATIM_CACHE_KEY) || '{}');
    const entry = store[cacheKey];
    if (entry && Date.now() - entry.ts < NOMINATIM_TTL_MS) {
      nominatimMemCache.set(cacheKey, entry);
      return entry.val;
    }
  } catch (_) {}
  return null;
}

function writeNominatimCache(cacheKey, val) {
  const entry = { ts: Date.now(), val };
  nominatimMemCache.set(cacheKey, entry);
  try {
    const encoded = JSON.stringify(entry);
    if (encoded.length > NOMINATIM_MAX_ITEM_BYTES) return;
    const store = JSON.parse(window.localStorage.getItem(NOMINATIM_CACHE_KEY) || '{}');
    store[cacheKey] = entry;
    let keys = Object.keys(store);
    while (JSON.stringify(store).length > NOMINATIM_MAX_TOTAL_BYTES && keys.length > 1) {
      keys.sort((a, b) => (store[a]?.ts || 0) - (store[b]?.ts || 0));
      delete store[keys.shift()];
    }
    window.localStorage.setItem(NOMINATIM_CACHE_KEY, JSON.stringify(store));
  } catch (_) {}
}

async function setCustomBoundary(lon, lat, radiusKm = 5.0, shape = 'hex', runSim = false) {
  const geom = buildRadiusPolygon(lon, lat, radiusKm, shape);
  return applyBoundaryGeometry(geom, runSim);
}

async function loadBoundaryByQuery(query, opts = {}) {
  if (!query) return false;
  // Prefer instant land-only server catalog boundaries (no maritime sea wedge, zero Nominatim delay)
  const qNorm = query.split(',')[0].trim().toLowerCase();
  const catHit = state.catalogBoundaries.find((b) => {
    const bn = b.name.toLowerCase();
    return bn === qNorm || (qNorm === 'melaka' && bn === 'malacca') || (qNorm === 'malacca' && bn === 'melaka');
  });
  if (catHit) {
    state.activeBoundaryName = catHit.name;
    return applyBoundaryGeometry(catHit.geom, opts.runSim !== false);
  }
  state.activeBoundaryName = query.split(',')[0].trim();
  const cacheKey = `poly:${query.toLowerCase().trim()}`;
  try {
    let hit = readNominatimCache(cacheKey);
    if (!hit) {
      const resp = await fetch(
        `https://nominatim.openstreetmap.org/search?format=json&polygon_geojson=1&polygon_threshold=0.005&limit=1&q=${encodeURIComponent(query)}`,
      );
      const hits = await resp.json();
      hit = hits?.[0] || null;
      if (hit) writeNominatimCache(cacheKey, hit);
    }
    const geom = hit?.geojson;
    if (geom && (geom.type === 'Polygon' || geom.type === 'MultiPolygon')) {
      return applyBoundaryGeometry(geom, opts.runSim !== false);
    }
    if (hit && hit.lat && hit.lon) {
      const custom = buildRadiusPolygon(
        parseFloat(hit.lon),
        parseFloat(hit.lat),
        opts.radiusKm || 5.0,
        opts.shape || 'hex',
      );
      return applyBoundaryGeometry(custom, opts.runSim !== false);
    }
  } catch (_) { /* offline */ }
  return false;
}

function decodeFramesBin(buffer) {
  const view = new DataView(buffer);
  const magic = String.fromCharCode(...new Uint8Array(buffer, 0, 8));
  if (magic !== 'ARUSFRM1') throw new Error('Invalid ARUSFRM1 binary header');
  const cols = view.getUint32(8, true);
  const rows = view.getUint32(12, true);
  const count = view.getUint32(16, true);
  const n = cols * rows;
  const frames = [];
  let offset = 20;
  for (let f = 0; f < count; f++) {
    const time_s = view.getFloat32(offset, true);
    offset += 4;
    const depth = new Float32Array(buffer, offset, n);
    offset += n * 4;
    const vx = new Float32Array(buffer, offset, n);
    offset += n * 4;
    const vy = new Float32Array(buffer, offset, n);
    offset += n * 4;
    frames.push({ time_s, depth, vx, vy });
  }
  return frames;
}

function seedParticles() {
  state.particles = [];
  for (let i = 0; i < 360; i++) {
    state.particles.push({
      x: Math.random(),
      y: Math.random(),
      age: Math.floor(Math.random() * 60),
      maxAge: 45 + Math.floor(Math.random() * 55),
    });
  }
}

// Multi-hue cool-water depth ramp: 0.15 -> 0.30 -> 0.60 -> 1.20 -> 2.40 -> 4.00 m+
function colorForDepth(h) {
  const cut = state.displayPrefs.depthCutoffM || 0.15;
  if (h < cut) return null;
  const fade = Math.min(1, (h - cut) / 0.04);
  const stops = [
    [cut,   103, 232, 249, 150], // #67e8f9 (0%: shallow >= cut)
    [0.30,    6, 182, 212, 192], // #06b6d4 (20%: 0.30 m shallow)
    [0.60,   37,  99, 235, 224], // #2563eb (40%: 0.60 m significant)
    [1.20,   99,  56, 238, 238], // #6338ee (60%: 1.20 m deep)
    [2.40,   82,  28, 164, 246], // #521ca4 (80%: 2.40 m very deep)
    [4.00,   41,   7,  72, 252], // #290748 (100%: 4.00 m+ extreme)
  ];
  if (h >= stops[stops.length - 1][0]) {
    const last = stops[stops.length - 1];
    return [last[1], last[2], last[3], last[4]];
  }
  for (let i = 0; i < stops.length - 1; i++) {
    const a = stops[i];
    const b = stops[i + 1];
    if (h <= b[0]) {
      const k = (h - a[0]) / (b[0] - a[0]);
      return [
        a[1] + k * (b[1] - a[1]),
        a[2] + k * (b[2] - a[2]),
        a[3] + k * (b[3] - a[3]),
        (a[4] + k * (b[4] - a[4])) * fade,
      ];
    }
  }
  return null;
}

function colorForVelocity(v, depthFade = 1.0) {
  if (v < 0.04 || depthFade <= 0.001) return null;
  const vFade = Math.min(1, (v - 0.04) / 0.12);
  const fade = vFade * depthFade;
  const t = Math.min(1, v / 1.4);
  if (t < 0.5) {
    const k = t / 0.5;
    return [45 - k * 43, 212 - k * 80, 191 + k * 8, (155 + k * 55) * fade];
  }
  const k = (t - 0.5) / 0.5;
  return [2 + k * 77, 132 - k * 62, 199 + k * 30, (210 + k * 30) * fade];
}

// DEFRA FD2320 Flood Hazard: HR = h * (v + 0.5)
function colorForHazard(hr) {
  if (hr < 0.04) return null;
  if (hr < 0.75) return [56, 189, 248, 165];
  if (hr < 1.25) return [250, 204, 21, 195];
  if (hr < 2.0)  return [249, 115, 22, 215];
  return [225, 29, 72, 232];
}

// Colorblind-safe diverging Teal (safer < 0) <-> Crimson (worse > 0)
function colorForDiff(d) {
  if (Math.abs(d) < 0.015) return null;
  const mag = Math.min(1, Math.abs(d) / 0.30);
  if (d < 0) return [13, 148, 136, 110 + mag * 125];
  return [225, 29, 72, 110 + mag * 125];
}

// Flood arrival time (onset_time_s): early arrival = urgent crimson/amber, late arrival = cool blue
function colorForArrival(onsetS, maxT) {
  if (!Number.isFinite(onsetS) || onsetS < 0) return null;
  const frac = Math.min(1, Math.max(0, onsetS / Math.max(1, maxT)));
  if (frac < 0.25) return [225, 29, 72, 215];
  if (frac < 0.50) return [249, 115, 22, 200];
  if (frac < 0.75) return [250, 204, 21, 185];
  return [56, 189, 248, 175];
}

function sampleBilinear(arr, active, cols, rows, fx, fy) {
  const c0 = Math.max(0, Math.min(cols - 1, Math.floor(fx)));
  const r0 = Math.max(0, Math.min(rows - 1, Math.floor(fy)));
  const c1 = Math.min(cols - 1, c0 + 1);
  const r1 = Math.min(rows - 1, r0 + 1);
  const tx = Math.max(0, Math.min(1, fx - c0));
  const ty = Math.max(0, Math.min(1, fy - r0));
  const i00 = r0 * cols + c0;
  const i10 = r0 * cols + c1;
  const i01 = r1 * cols + c0;
  const i11 = r1 * cols + c1;
  if (!active[i00]) return null;
  const v00 = arr[i00];
  const v10 = active[i10] ? arr[i10] : v00;
  const v01 = active[i01] ? arr[i01] : v00;
  const v11 = active[i11] ? arr[i11] : v00;
  return (v00 * (1 - tx) + v10 * tx) * (1 - ty) + (v01 * (1 - tx) + v11 * tx) * ty;
}

function updateSmoothWaterImage(meta, env, frame) {
  const cols = meta.cols;
  const rows = meta.rows;
  ensureRasterCanvasSize(cols, rows);
  const W = rasterCanvas.width;
  const H = rasterCanvas.height;
  const img = rasterCtx.createImageData(W, H);
  const data = img.data;

  let speedArr = null;
  if (state.layer === 'velocity' || state.layer === 'hazard') {
    speedArr = new Float32Array(cols * rows);
    for (let i = 0; i < cols * rows; i++) {
      speedArr[i] = Math.hypot(frame.vx[i], frame.vy[i]);
    }
  }

  const landMask = (
    !state.uploadedDem
    && state.cachedDem
    && state.cachedDem.landMask
    && state.cachedDem.maskW === W
    && state.cachedDem.maskH === H
  ) ? state.cachedDem.landMask : null;

  for (let py = 0; py < H; py++) {
    const fy = Math.min(rows - 1, Math.max(0, (1 - (py + 0.5) / H) * rows - 0.5));
    const rNearest = Math.min(rows - 1, Math.max(0, Math.round(fy)));
    for (let px = 0; px < W; px++) {
      const fx = Math.min(cols - 1, Math.max(0, ((px + 0.5) / W) * cols - 0.5));
      const cNearest = Math.min(cols - 1, Math.max(0, Math.round(fx)));
      const out = (py * W + px) * 4;

      if (!meta.active_mask[rNearest * cols + cNearest]) {
        continue;
      }
      if (landMask && !landMask[py * W + px]) {
        continue;
      }

      let rgba = null;
      const depthSrc = state.envelopeMode ? env.max_depth_m : frame.depth;
      const minD = Math.max(0.02, state.displayPrefs.depthCutoffM || 0.08);
      if (state.layer === 'depth') {
        const h = sampleBilinear(depthSrc, meta.active_mask, cols, rows, fx, fy);
        if (h !== null) rgba = colorForDepth(h);
      } else if (state.layer === 'velocity') {
        const h = sampleBilinear(depthSrc, meta.active_mask, cols, rows, fx, fy);
        if (h !== null && h >= minD) {
          const depthFade = Math.min(1, (h - minD) / Math.max(0.06, minD * 0.6));
          const src = state.envelopeMode ? env.max_speed_m_s : speedArr;
          const sp = sampleBilinear(src, meta.active_mask, cols, rows, fx, fy);
          if (sp !== null) rgba = colorForVelocity(sp, depthFade);
        }
      } else if (state.layer === 'hazard') {
        const h = sampleBilinear(depthSrc, meta.active_mask, cols, rows, fx, fy);
        if (h !== null && h >= minD) {
          const sp = sampleBilinear(speedArr, meta.active_mask, cols, rows, fx, fy);
          const hr = state.envelopeMode
            ? sampleBilinear(env.max_hazard_m2_s, meta.active_mask, cols, rows, fx, fy)
            : (sp !== null ? h * (sp + 0.5) : null);
          if (hr !== null) rgba = colorForHazard(hr);
        }
      } else if (state.layer === 'arrival') {
        const hPeak = sampleBilinear(env.max_depth_m, meta.active_mask, cols, rows, fx, fy);
        if (hPeak !== null && hPeak >= minD) {
          const onset = env.onset_time_s[rNearest * cols + cNearest];
          const maxT = state.frames.length ? (state.frames[state.frames.length - 1].time_s || 360) : 360;
          rgba = colorForArrival(onset, maxT);
        }
      } else if (state.layer === 'diff' && state.diffData) {
        const d = sampleBilinear(state.diffData.delta_max_depth_m, meta.active_mask, cols, rows, fx, fy);
        if (d !== null) rgba = colorForDiff(d);
      }

      if (rgba) {
        data[out] = rgba[0];
        data[out + 1] = rgba[1];
        data[out + 2] = rgba[2];
        data[out + 3] = Math.round(rgba[3]);
      }
    }
  }
  rasterCtx.putImageData(img, 0, 0);

  const [minLon, minLat, maxLon, maxLat] = meta.wgs84_bounds;
  if (state.boundaryGeoJson) {
    rasterCtx.save();
    rasterCtx.globalCompositeOperation = 'destination-in';
    rasterCtx.beginPath();
    const traceRing = (ring) => {
      for (let i = 0; i < ring.length; i++) {
        const x = ((ring[i][0] - minLon) / (maxLon - minLon)) * W;
        const y = ((maxLat - ring[i][1]) / (maxLat - minLat)) * H;
        if (i === 0) rasterCtx.moveTo(x, y);
        else rasterCtx.lineTo(x, y);
      }
      rasterCtx.closePath();
    };
    const geom = state.boundaryGeoJson;
    if (geom.type === 'Polygon' && Array.isArray(geom.coordinates?.[0])) {
      traceRing(geom.coordinates[0]);
    } else if (geom.type === 'MultiPolygon' && Array.isArray(geom.coordinates)) {
      for (const poly of geom.coordinates) {
        if (Array.isArray(poly?.[0])) traceRing(poly[0]);
      }
    }
    rasterCtx.fillStyle = '#000000';
    rasterCtx.fill('evenodd');
    rasterCtx.restore();
  }
  const coords = [[minLon, maxLat], [maxLon, maxLat], [maxLon, minLat], [minLon, minLat]];
  let url = state.frameRasterCache.get(lastRasterKey);
  if (!url) {
    url = rasterCanvas.toDataURL('image/png');
    if (state.frameRasterCache.size >= 512) {
      const oldestKey = state.frameRasterCache.keys().next().value;
      if (oldestKey !== undefined) state.frameRasterCache.delete(oldestKey);
    }
    state.frameRasterCache.set(lastRasterKey, url);
  }
  if (map.getSource('arus-water-img')) {
    map.getSource('arus-water-img').updateImage({ url, coordinates: coords });
  } else {
    map.addSource('arus-water-img', { type: 'image', url, coordinates: coords });
    const anchor = map.getLayer('arus-river-halo')
      ? 'arus-river-halo'
      : (findFloodInsertBeforeId() || 'arus-particles-line');
    map.addLayer(
      {
        id: 'arus-water-smooth',
        type: 'raster',
        source: 'arus-water-img',
        paint: { 'raster-opacity': floodOpacityExpr(state.displayPrefs.floodOpacity), 'raster-resampling': 'linear', 'raster-fade-duration': 0 },
      },
      anchor,
    );
  }
}

function renderSecondaryLiveOverlays(forceRaster) {
  if (!map || !layersReady) return;
  const showSecondary = state.profile === 'public' && state.displayPrefs.showFlood;
  const anchor = map.getLayer('arus-river-halo') ? 'arus-river-halo' : (findFloodInsertBeforeId() || (map.getLayer('arus-particles-line') ? 'arus-particles-line' : undefined));
  const vb = map.getBounds();
  const vMinLon = vb.getWest();
  const vMaxLon = vb.getEast();
  const vMinLat = vb.getSouth();
  const vMaxLat = vb.getNorth();
  const sortedOverlays = Array.from(state.liveOverlays.entries()).sort((a, b) => {
    const dxA = Number.isFinite(a[1].dx_m) ? a[1].dx_m : (Number(a[1].grid?.metadata?.dx_m) || 500);
    const dxB = Number.isFinite(b[1].dx_m) ? b[1].dx_m : (Number(b[1].grid?.metadata?.dx_m) || 500);
    if (dxB !== dxA) return dxB - dxA;
    return a[0].localeCompare(b[0]);
  });
  const useWebGLSecondary = webglFlood.isSupported() && !state.boundaryGeoJson && state.layer !== 'diff';
  if (useWebGLSecondary) {
    webglFlood.ensureAttached(map, anchor);
    webglFlood.setMode(state.layer);
    webglFlood.setMinDepth(state.displayPrefs.depthCutoffM || 0.08);
    webglFlood.setOpacity(state.displayPrefs.floodOpacity);
    webglFlood.setVisible(state.displayPrefs.showFlood);
  }
  let addedAnyLayer = false;
  for (const [basinId, ov] of sortedOverlays) {
    const srcId = `arus-live-img-${basinId}`;
    const layerId = `arus-live-layer-${basinId}`;
    const glSlotId = `live:${basinId}`;
    if (!showSecondary || basinId === state.liveBasinId) {
      if (map.getLayer(layerId)) map.setLayoutProperty(layerId, 'visibility', 'none');
      if (useWebGLSecondary) webglFlood.removeSlot(glSlotId);
      continue;
    }
    const meta = ov.grid.metadata;
    const [bMinLon, bMinLat, bMaxLon, bMaxLat] = meta.wgs84_bounds;
    // Skip expensive rasterization for basins completely outside current viewport
    if (bMaxLon < vMinLon || bMinLon > vMaxLon || bMaxLat < vMinLat || bMinLat > vMaxLat) {
      continue;
    }
    const env = ov.grid.envelope;
    const fIdx = Math.min(state.frameIdx, ov.frames.length - 1);
    const frame = ov.frames[fIdx];
    const bTag = state.boundaryGeoJson ? (state.activeBoundaryName || 'b') : '';
    const key = `sec:${basinId}:${ov.grid.run_id || ''}:${fIdx}:${state.layer}:${state.envelopeMode}:${state.displayPrefs.depthCutoffM}:${bTag}`;
    if (useWebGLSecondary) {
      if (map.getLayer(layerId)) map.setLayoutProperty(layerId, 'visibility', 'none');
      if (forceRaster || ov.lastKey !== key) {
        ov.lastKey = key;
        const cols = meta.cols;
        const rows = meta.rows;
        const n = cols * rows;
        let field = null;
        if (state.layer === 'depth') {
          field = state.envelopeMode ? env.max_depth_m : frame.depth;
        } else if (state.layer === 'velocity') {
          if (state.envelopeMode) {
            field = env.max_speed_m_s;
          } else {
            if (!ov._fieldScratch || ov._fieldScratch.length !== n) ov._fieldScratch = new Float32Array(n);
            for (let i = 0; i < n; i++) ov._fieldScratch[i] = Math.hypot(frame.vx[i], frame.vy[i]);
            field = ov._fieldScratch;
          }
        } else if (state.layer === 'hazard') {
          if (state.envelopeMode) {
            field = env.max_hazard_m2_s;
          } else {
            if (!ov._fieldScratch || ov._fieldScratch.length !== n) ov._fieldScratch = new Float32Array(n);
            for (let i = 0; i < n; i++) ov._fieldScratch[i] = frame.depth[i] * (Math.hypot(frame.vx[i], frame.vy[i]) + 0.5);
            field = ov._fieldScratch;
          }
        } else if (state.layer === 'arrival') {
          field = env.onset_time_s;
        }
        if (field && field.length === n) {
          if (!ov._maskU8 || ov._maskU8.length !== n) {
            ov._maskU8 = new Uint8Array(n);
            for (let i = 0; i < n; i++) ov._maskU8[i] = meta.active_mask[i] ? 255 : 0;
          }
          webglFlood.setSlot(glSlotId, {
            cols,
            rows,
            bounds: meta.wgs84_bounds,
            field: field instanceof Float32Array ? field : Float32Array.from(field),
            mask: ov._maskU8,
            dxM: meta.dx_m,
            rowOrientation: 'south-up',
            visible: true,
          });
        }
      }
      continue;
    }
    if (forceRaster || ov.lastKey !== key || !map.getSource(srcId)) {
      ov.lastKey = key;
      let url = state.frameRasterCache.get(key);
      if (!url) {
        const cols = meta.cols;
        const rows = meta.rows;
        ensureRasterCanvasSize(cols, rows);
        const W = rasterCanvas.width;
        const H = rasterCanvas.height;
        const img = rasterCtx.createImageData(W, H);
        const data = img.data;
        let speedArr = null;
        if (state.layer === 'velocity' || state.layer === 'hazard') {
          speedArr = new Float32Array(cols * rows);
          for (let i = 0; i < cols * rows; i++) speedArr[i] = Math.hypot(frame.vx[i], frame.vy[i]);
        }
        for (let py = 0; py < H; py++) {
          const fy = Math.min(rows - 1, Math.max(0, (1 - (py + 0.5) / H) * rows - 0.5));
          const rN = Math.min(rows - 1, Math.max(0, Math.round(fy)));
          for (let px = 0; px < W; px++) {
            const fx = Math.min(cols - 1, Math.max(0, ((px + 0.5) / W) * cols - 0.5));
            const cN = Math.min(cols - 1, Math.max(0, Math.round(fx)));
            if (!meta.active_mask[rN * cols + cN]) continue;
            let rgba = null;
            const depthSrc = state.envelopeMode ? env.max_depth_m : frame.depth;
            const minD = Math.max(0.02, state.displayPrefs.depthCutoffM || 0.08);
            if (state.layer === 'depth') {
              const h = sampleBilinear(depthSrc, meta.active_mask, cols, rows, fx, fy);
              if (h !== null) rgba = colorForDepth(h);
            } else if (state.layer === 'velocity') {
              const h = sampleBilinear(depthSrc, meta.active_mask, cols, rows, fx, fy);
              if (h !== null && h >= minD) {
                const depthFade = Math.min(1, (h - minD) / Math.max(0.06, minD * 0.6));
                const src = state.envelopeMode ? env.max_speed_m_s : speedArr;
                const sp = sampleBilinear(src, meta.active_mask, cols, rows, fx, fy);
                if (sp !== null) rgba = colorForVelocity(sp, depthFade);
              }
            } else if (state.layer === 'hazard') {
              const h = sampleBilinear(depthSrc, meta.active_mask, cols, rows, fx, fy);
              if (h !== null && h >= minD) {
                const sp = sampleBilinear(speedArr, meta.active_mask, cols, rows, fx, fy);
                const hr = state.envelopeMode
                  ? sampleBilinear(env.max_hazard_m2_s, meta.active_mask, cols, rows, fx, fy)
                  : (sp !== null ? h * (sp + 0.5) : null);
                if (hr !== null) rgba = colorForHazard(hr);
              }
            } else if (state.layer === 'arrival') {
              const hPeak = sampleBilinear(env.max_depth_m, meta.active_mask, cols, rows, fx, fy);
              if (hPeak !== null && hPeak >= minD) {
                const onset = env.onset_time_s[rN * cols + cN];
                const maxT = ov.frames.length ? (ov.frames[ov.frames.length - 1].time_s || 360) : 360;
                rgba = colorForArrival(onset, maxT);
              }
            }
            if (rgba) {
              const out = (py * W + px) * 4;
              data[out] = rgba[0];
              data[out + 1] = rgba[1];
              data[out + 2] = rgba[2];
              data[out + 3] = Math.round(rgba[3]);
            }
          }
        }
        rasterCtx.putImageData(img, 0, 0);
        if (state.boundaryGeoJson) {
          rasterCtx.save();
          rasterCtx.globalCompositeOperation = 'destination-in';
          rasterCtx.beginPath();
          const traceRing = (ring) => {
            for (let i = 0; i < ring.length; i++) {
              const x = ((ring[i][0] - bMinLon) / (bMaxLon - bMinLon)) * W;
              const y = ((bMaxLat - ring[i][1]) / (bMaxLat - bMinLat)) * H;
              if (i === 0) rasterCtx.moveTo(x, y);
              else rasterCtx.lineTo(x, y);
            }
            rasterCtx.closePath();
          };
          const geom = state.boundaryGeoJson;
          if (geom.type === 'Polygon' && Array.isArray(geom.coordinates?.[0])) {
            traceRing(geom.coordinates[0]);
          } else if (geom.type === 'MultiPolygon' && Array.isArray(geom.coordinates)) {
            for (const poly of geom.coordinates) {
              if (Array.isArray(poly?.[0])) traceRing(poly[0]);
            }
          }
          rasterCtx.fillStyle = '#000000';
          rasterCtx.fill('evenodd');
          rasterCtx.restore();
        }
        url = rasterCanvas.toDataURL('image/png');
        if (state.frameRasterCache.size >= 512) {
          const oldestKey = state.frameRasterCache.keys().next().value;
          if (oldestKey !== undefined) state.frameRasterCache.delete(oldestKey);
        }
        state.frameRasterCache.set(key, url);
      }
      const coords = [[bMinLon, bMaxLat], [bMaxLon, bMaxLat], [bMaxLon, bMinLat], [bMinLon, bMinLat]];
      if (map.getSource(srcId)) {
        try { map.getSource(srcId).updateImage({ url, coordinates: coords }); } catch (_) {}
      } else {
        try {
          map.addSource(srcId, { type: 'image', url, coordinates: coords });
          const isUrban = ov.tier === 'urban-2d' || (Number.isFinite(ov.dx_m) && ov.dx_m <= 100);
          const layerSpec = {
            id: layerId,
            type: 'raster',
            source: srcId,
            paint: { 'raster-opacity': floodOpacityExpr(state.displayPrefs.floodOpacity), 'raster-resampling': 'linear', 'raster-fade-duration': 0 },
          };
          if (isUrban) layerSpec.minzoom = 9.5;
          map.addLayer(layerSpec, anchor);
          addedAnyLayer = true;
        } catch (_) {}
      }
    }
    if (map.getLayer(layerId) && map.getLayoutProperty(layerId, 'visibility') !== 'visible') {
      map.setLayoutProperty(layerId, 'visibility', 'visible');
    }
  }
  if (addedAnyLayer) {
    for (const [basinId] of sortedOverlays) {
      const layerId = `arus-live-layer-${basinId}`;
      if (map.getLayer(layerId)) {
        try { map.moveLayer(layerId, anchor); } catch (_) {}
      }
    }
  }
}

let webglFieldScratch = null;
let webglMaskScratch = null;

function clearWebGLFloodSimulate() {
  webglFlood.clearSlots();
  webglFlood.setVisible(false);
  if (map && map.getLayer('arus-water-smooth')) {
    const showLegacy = state.profile === 'public' && state.displayPrefs.showFlood;
    map.setLayoutProperty('arus-water-smooth', 'visibility', showLegacy ? 'visible' : 'none');
  }
}

function syncWebGLFloodSimulateFrame(meta, env, frame) {
  if (!map || !webglFlood.isSupported()) {
    return false;
  }
  const anchor = map.getLayer('arus-river-halo')
    ? 'arus-river-halo'
    : (findFloodInsertBeforeId() || (map.getLayer('arus-particles-line') ? 'arus-particles-line' : undefined));
  if (!webglFlood.ensureAttached(map, anchor)) {
    return false;
  }

  const cols = meta.cols;
  const rows = meta.rows;
  const n = cols * rows;
  if (!(n > 0)) return false;

  let field = null;
  if (state.layer === 'depth') {
    field = state.envelopeMode ? env.max_depth_m : frame.depth;
  } else if (state.layer === 'velocity') {
    if (state.envelopeMode) {
      field = env.max_speed_m_s;
    } else {
      if (!webglFieldScratch || webglFieldScratch.length !== n) {
        webglFieldScratch = new Float32Array(n);
      }
      for (let i = 0; i < n; i++) {
        webglFieldScratch[i] = Math.hypot(frame.vx[i], frame.vy[i]);
      }
      field = webglFieldScratch;
    }
  } else if (state.layer === 'hazard') {
    if (state.envelopeMode) {
      field = env.max_hazard_m2_s;
    } else {
      if (!webglFieldScratch || webglFieldScratch.length !== n) {
        webglFieldScratch = new Float32Array(n);
      }
      for (let i = 0; i < n; i++) {
        webglFieldScratch[i] = frame.depth[i] * (Math.hypot(frame.vx[i], frame.vy[i]) + 0.5);
      }
      field = webglFieldScratch;
    }
  } else if (state.layer === 'arrival') {
    field = env.onset_time_s;
  } else if (state.layer === 'diff' && state.diffData) {
    field = state.diffData.delta_max_depth_m;
  }
  if (!field || field.length !== n) {
    return false;
  }

  if (!webglMaskScratch || webglMaskScratch.length !== n) {
    webglMaskScratch = new Uint8Array(n);
  }
  const useBoundaryMask = Boolean(
    state.boundaryGeoJson && state.boundaryCellMask && state.boundaryCellMask.length === n,
  );
  for (let i = 0; i < n; i++) {
    const valid = Boolean(meta.active_mask[i]) && (!useBoundaryMask || Boolean(state.boundaryCellMask[i]));
    webglMaskScratch[i] = valid ? 255 : 0;
  }

  const maxT = state.frames.length ? (state.frames[state.frames.length - 1].time_s || 360) : 360;
  webglFlood.setMode(state.layer);
  webglFlood.setMinDepth(state.displayPrefs.depthCutoffM || 0.08);
  webglFlood.setDuration(maxT);
  webglFlood.setOpacity(state.displayPrefs.floodOpacity);
  webglFlood.setVisible(state.displayPrefs.showFlood);
  const ok = webglFlood.setSlot('sim-active', {
    cols,
    rows,
    bounds: meta.wgs84_bounds,
    field: field instanceof Float32Array ? field : Float32Array.from(field),
    mask: webglMaskScratch,
    dxM: meta.dx_m,
    rowOrientation: 'south-up',
    visible: true,
  });
  if (!ok) return false;
  if (map.getLayer('arus-water-smooth')) {
    map.setLayoutProperty('arus-water-smooth', 'visibility', 'none');
  }
  return true;
}

function renderFloodCanvas(forceRaster) {
  if (typeof renderWeatherOverlay === 'function') renderWeatherOverlay();
  if (!state.grid || !state.frames.length || !layersReady) return;
  renderSecondaryLiveOverlays(forceRaster);
  if (state.profile === 'public') {
    refreshAlertsAndBeacons();
  }
  const meta = state.grid.metadata;
  const env = state.grid.envelope;
  const cols = meta.cols;
  const rows = meta.rows;
  const [minLon, minLat, maxLon, maxLat] = meta.wgs84_bounds;
  const dLon = (maxLon - minLon) / cols;
  const dLat = (maxLat - minLat) / rows;
  const frame = state.frames[Math.min(state.frameIdx, state.frames.length - 1)];

  const rasterKey = `${state.profile}:${state.runId}:${state.boundaryVersion || 0}:${state.frameIdx}:${state.layer}:${state.envelopeMode}:${state.displayPrefs.depthCutoffM}`;
  if (forceRaster || rasterKey !== lastRasterKey) {
    lastRasterKey = rasterKey;
    if (syncWebGLFloodSimulateFrame(meta, env, frame)) {
      // Rendered directly via MapLibre v5 WebGL2 custom layer (no rasterCanvas.toDataURL).
    } else {
      const cachedUrl = state.frameRasterCache.get(rasterKey);
      if (cachedUrl && map.getSource('arus-water-img')) {
        const coords = [[minLon, maxLat], [maxLon, maxLat], [maxLon, minLat], [minLon, minLat]];
        map.getSource('arus-water-img').updateImage({ url: cachedUrl, coordinates: coords });
      } else {
        updateSmoothWaterImage(meta, env, frame);
      }
      if (map.getLayer('arus-water-smooth')) {
        map.setLayoutProperty('arus-water-smooth', 'visibility', state.displayPrefs.showFlood ? 'visible' : 'none');
      }
    }
  }

  const particleFeatures = [];
  if (state.particlesOn && state.displayPrefs.showParticles && state.displayPrefs.showFlood && state.layer !== 'diff') {
    for (const p of state.particles) {
      const c = Math.min(cols - 1, Math.max(0, Math.floor(p.x * cols)));
      const r = Math.min(rows - 1, Math.max(0, Math.floor(p.y * rows)));
      const idx = r * cols + c;
      const h = frame.depth[idx];
      const vx = frame.vx[idx];
      const vy = frame.vy[idx];
      const sp = Math.hypot(vx, vy);
      if (!meta.active_mask[idx] || h < 0.03 || sp < 0.02 || p.age >= p.maxAge) {
        p.x = Math.random();
        p.y = Math.random();
        p.age = 0;
        continue;
      }
      const lon0 = minLon + p.x * (maxLon - minLon);
      const lat0 = minLat + p.y * (maxLat - minLat);
      const step = 0.015;
      const nx = p.x + vx * step;
      const ny = p.y + vy * step;
      const lon1 = minLon + nx * (maxLon - minLon);
      const lat1 = minLat + ny * (maxLat - minLat);
      const opacity = Math.min(0.85, 0.32 + sp * 0.65) * (1 - p.age / p.maxAge);
      particleFeatures.push({
        type: 'Feature',
        geometry: { type: 'LineString', coordinates: [[lon0, lat0], [lon1, lat1]] },
        properties: { color: '#ffffff', opacity },
      });
      p.x = nx;
      p.y = ny;
      p.age += 1;
      if (p.x < 0 || p.x > 1 || p.y < 0 || p.y > 1) {
        p.x = Math.random();
        p.y = Math.random();
        p.age = 0;
      }
    }
  }

  const pSrc = map.getSource('arus-particles');
  if (pSrc && (state.playing || forceRaster || particleFeatures.length === 0)) {
    pSrc.setData({ type: 'FeatureCollection', features: particleFeatures });
  }
  if (forceRaster || state.staticVectorsDirty) {
    state.staticVectorsDirty = false;
    const activeIvs = state.interventions.length > 0
      ? state.interventions
      : (state.profile === 'public' ? (state.liveInterventions || []) : []);
    const ivFeatures = activeIvs.map((iv) => {
      const lon0 = minLon + iv.col * dLon;
      const lat0 = minLat + iv.row * dLat;
      return {
        type: 'Feature',
        geometry: {
          type: 'Polygon',
          coordinates: [[[lon0, lat0], [lon0 + dLon, lat0], [lon0 + dLon, lat0 + dLat], [lon0, lat0 + dLat], [lon0, lat0]]],
        },
        properties: { color: iv.delta_m > 0 ? '#d97706' : '#0d9488' },
      };
    });
    const xsecFeatures = [];
    if (state.xsecPts.length === 1) {
      const a = state.xsecPts[0];
      const cx = minLon + (a.col + 0.5) * dLon;
      const cy = minLat + (a.row + 0.5) * dLat;
      xsecFeatures.push({
        type: 'Feature',
        geometry: { type: 'LineString', coordinates: [[cx - dLon * 0.4, cy], [cx + dLon * 0.4, cy]] },
        properties: {},
      });
    } else if (state.xsecPts.length === 2) {
      const [a, b] = state.xsecPts;
      xsecFeatures.push({
        type: 'Feature',
        geometry: {
          type: 'LineString',
          coordinates: [
            [minLon + (a.col + 0.5) * dLon, minLat + (a.row + 0.5) * dLat],
            [minLon + (b.col + 0.5) * dLon, minLat + (b.row + 0.5) * dLat],
          ],
        },
        properties: {},
      });
    }
    const ivSrc = map.getSource('arus-iv-polys');
    const xSrc = map.getSource('arus-xsec');
    if (ivSrc) ivSrc.setData({ type: 'FeatureCollection', features: ivFeatures });
    if (xSrc) xSrc.setData({ type: 'FeatureCollection', features: xsecFeatures });
    updateFloodPinsLayer();
  }
}

function updateFloodPinsLayer() {
  if (!map || !map.getSource('arus-flood-pins')) return;
  const pins = (state.profile === 'researcher' && Array.isArray(state.observedGauges)) ? state.observedGauges : [];
  const features = pins
    .filter((p) => Number.isFinite(p.lon) && Number.isFinite(p.lat))
    .map((p, idx) => ({
      type: 'Feature',
      geometry: { type: 'Point', coordinates: [p.lon, p.lat] },
      properties: {
        idx,
        depth_m: Number(p.depth_m) || 0.5,
        label: `Pin ${fmtDepth(Number(p.depth_m) || 0.5, 1)}`,
      },
    }));
  map.getSource('arus-flood-pins').setData({ type: 'FeatureCollection', features });
}

function lngLatToCell(lon, lat) {
  if (!state.grid) return null;
  const meta = state.grid.metadata;
  const [minLon, minLat, maxLon, maxLat] = meta.wgs84_bounds;
  if (lon < minLon || lon > maxLon || lat < minLat || lat > maxLat) return null;
  const col = Math.min(meta.cols - 1, Math.max(0, Math.floor(((lon - minLon) / (maxLon - minLon)) * meta.cols)));
  const row = Math.min(meta.rows - 1, Math.max(0, Math.floor(((lat - minLat) / (maxLat - minLat)) * meta.rows)));
  return { col, row, idx: row * meta.cols + col };
}

function handleHover(lon, lat) {
  updateHoverBoundary(lon, lat);
  const el = $('telemetry');
  const hit = lngLatToCell(lon, lat);
  if (!hit || !state.frames.length) {
    el.textContent = `${lat.toFixed(4)}°, ${lon.toFixed(4)}°`;
    return;
  }
  const meta = state.grid.metadata;
  if (!meta.active_mask[hit.idx]) {
    el.textContent = 'NODATA (out of coverage)';
    return;
  }
  const frame = state.frames[Math.min(state.frameIdx, state.frames.length - 1)];
  const z = meta.bed_m[hit.idx];
  const h = frame.depth[hit.idx];
  const sp = Math.hypot(frame.vx[hit.idx], frame.vy[hit.idx]);
  el.textContent = `z ${fmtDepth(z, 1)} · h ${fmtDepth(h, 2)} · |v| ${fmtSpeed(sp, 2)}`;
}

function addInterventionCell(col, row, delta_m, reason) {
  if (!state.grid) return;
  const { cols, rows } = state.grid.metadata;
  if (col < 0 || row < 0 || col >= cols || row >= rows) return;
  const existing = state.interventions.findIndex((iv) => iv.col === col && iv.row === row);
  if (existing >= 0) {
    state.interventions[existing] = { col, row, delta_m, reason };
  } else {
    state.interventions.push({ col, row, delta_m, reason });
  }
}

function rasterizeBundSegment(c0, r0, c1, r1, delta_m, reason) {
  let x0 = c0, y0 = r0;
  const dx = Math.abs(c1 - c0), dy = Math.abs(r1 - r0);
  const sx = c0 < c1 ? 1 : -1, sy = r0 < r1 ? 1 : -1;
  let err = dx - dy;
  while (true) {
    addInterventionCell(x0, y0, delta_m, reason);
    if (x0 + 1 < state.grid.metadata.cols && dx < dy) addInterventionCell(x0 + 1, y0, delta_m, reason);
    else if (y0 + 1 < state.grid.metadata.rows && dy <= dx) addInterventionCell(x0, y0 + 1, delta_m, reason);
    if (x0 === c1 && y0 === r1) break;
    const e2 = 2 * err;
    if (e2 > -dy) { err -= dy; x0 += sx; }
    if (e2 < dx) { err += dx; y0 += sy; }
  }
}

function addBundLine(points, heightM = 2.0, reason = 'riverbank flood bund') {
  if (!state.grid || !Array.isArray(points) || points.length === 0) return;
  const cells = points
    .map(([lat, lon]) => lngLatToCell(lon, lat))
    .filter(Boolean);
  if (cells.length === 0) return;
  const delta = Number.isFinite(heightM) ? heightM : 2.0;
  if (cells.length === 1) {
    addInterventionCell(cells[0].col, cells[0].row, delta, reason);
  } else {
    for (let i = 0; i < cells.length - 1; i++) {
      rasterizeBundSegment(cells[i].col, cells[i].row, cells[i + 1].col, cells[i + 1].row, delta, reason);
    }
  }
  state.lastBundCell = cells[cells.length - 1];
  state.staticVectorsDirty = true;
  updateInterventionBar();
  renderFloodCanvas(false);
}

function breachBund(lat, lon, radiusCells = 2) {
  if (!state.grid || state.interventions.length === 0) return;
  const hit = lngLatToCell(lon, lat);
  if (!hit) return;
  if (state.baselineInterventions.length === 0) {
    state.baselineInterventions = state.interventions.map((iv) => ({ ...iv }));
  }
  const r2 = radiusCells * radiusCells;
  state.interventions = state.interventions.filter((iv) => {
    const dc = iv.col - hit.col;
    const dr = iv.row - hit.row;
    return dc * dc + dr * dr > r2;
  });
  state.staticVectorsDirty = true;
  updateInterventionBar();
  renderFloodCanvas(false);
}

function handleMapClick(lon, lat, evt = null, mobileCtl = null) {
  if (state.pinDropMode) {
    setPinDropMode(false);
    dropLivePinAt(lon, lat);
    return;
  }
  if (state.pickingStressSite) {
    state.pickingStressSite = false;
    document.body.classList.remove('picking-site');
    state.stressSite = { lat, lon };
    if ($('sim-stress-coord')) {
      $('sim-stress-coord').textContent = `${lat.toFixed(4)}°, ${lon.toFixed(4)}°`;
    }
    if ($('sim-modal')) $('sim-modal').classList.remove('hidden');
    return;
  }
  if (state.tool === 'pick') {
    state.center = { lon, lat };
    state.uploadedDem = null;
    state.cachedDem = null;
    if ($('coord-search')) $('coord-search').value = `${lat.toFixed(4)}, ${lon.toFixed(4)}`;
    setCustomPresetLabel(`Custom · ${lat.toFixed(4)}, ${lon.toFixed(4)}`);
    if (map) map.flyTo({ center: [lon, lat], zoom: Math.max(map.getZoom(), 11.5), duration: 700 });
    updateSimDraftSummary();
    showToast('Basin center updated in draft — click Run Simulation when ready.');
    return;
  }
  if (state.profile === 'public') {
    if (window.innerWidth <= 768 && mobileCtl) {
      const target = evt?.originalEvent?.target;
      if (target && target.closest && target.closest('.maplibregl-marker, .maplibregl-popup, .maplibregl-ctrl, .hud')) {
        return;
      }
      const bodyCl = document.body.classList;
      const alertsOpen = $('alerts-dropdown') && !$('alerts-dropdown').classList.contains('hidden');
      const hasOpenOverlay = bodyCl.contains('mob-menu-open')
        || bodyCl.contains('mob-tools-open')
        || bodyCl.contains('mob-summary-open')
        || bodyCl.contains('mob-layers-open')
        || alertsOpen
        || Boolean(overlayState.activeShelterPopup)
        || Boolean(overlayState.activeFfrPopup);
      if (hasOpenOverlay) return;
      if (state.verdictTarget) {
        clearLivePin();
        return;
      }
      const now = performance.now();
      if (now - mobileCtl.getMobileLastMultiTouchTs() < 500) return;
      const downTs = mobileCtl.getMobileTouchDownTs();
      if (downTs > 0 && now - downTs > 320 && now - downTs < 3000) return;
      if (map && map.getZoom() < 8.0) return;
      mobileCtl.scheduleMobileTap(() => {
        if (state.profile === 'public' && window.innerWidth <= 768) {
          dropLivePinAt(lon, lat);
        }
      });
      return;
    }
    const target = evt?.originalEvent?.target;
    if (target && target.closest && target.closest('.maplibregl-marker, .maplibregl-popup, .maplibregl-ctrl, .hud')) {
      return;
    }
    if (atlasHydroState.available) {
      openLandDrainageInspector(lon, lat, evt);
    }
    return;
  }
  if (state.tool === 'floodpin') {
    const depthM = parseFloat($('fp-depth')?.value || '0.5') || 0.5;
    state.observedGauges.push({ lat, lon, depth_m: depthM, radius_cells: 3 });
    state.staticVectorsDirty = true;
    updateFloodPinBar();
    updateFloodPinsLayer();
    renderScenarioObjects();
    showToast(`Added observed ${fmtDepth(depthM, 1)} flood pin (${state.observedGauges.length} total). Click Run Simulation when ready.`);
    return;
  }
  const hit = lngLatToCell(lon, lat);
  if (!hit) {
    if (state.tool === 'bund' || state.tool === 'pond') {
      showToast('Run a baseline simulation first (or click inside the active basin) before placing bunds/ponds.');
    }
    return;
  }

  if (state.tool === 'bund') {
    const heightM = parseFloat($('bund-height')?.value || '2.0') || 2.0;
    const reason = `raised flood bund (+${heightM.toFixed(1)} m)`;
    const prevLen = state.interventions.length;
    if (state.lastBundCell) {
      rasterizeBundSegment(state.lastBundCell.col, state.lastBundCell.row, hit.col, hit.row, heightM, reason);
    } else {
      addInterventionCell(hit.col, hit.row, heightM, reason);
    }
    const addedCells = state.interventions.slice(prevLen).map((c) => ({ ...c }));
    if (addedCells.length > 0) {
      state.interventionStrokes.push({
        id: `bund-${Date.now()}-${Math.random().toString(36).slice(2, 6)}`,
        kind: 'bund',
        label: `Bund +${heightM.toFixed(1)}m (${addedCells.length}c)`,
        cells: addedCells,
      });
    }
    state.lastBundCell = { col: hit.col, row: hit.row };
    state.staticVectorsDirty = true;
    updateInterventionBar();
    renderScenarioObjects();
    renderFloodCanvas(false);
    return;
  }

  if (state.tool === 'pond') {
    const delta = -0.8;
    const reason = 'detention pond';
    const prevLen = state.interventions.length;
    for (let dr = 0; dr <= 1; dr++) {
      for (let dc = 0; dc <= 1; dc++) {
        addInterventionCell(hit.col + dc, hit.row + dr, delta, reason);
      }
    }
    const addedCells = state.interventions.slice(prevLen).map((c) => ({ ...c }));
    if (addedCells.length > 0) {
      state.interventionStrokes.push({
        id: `pond-${Date.now()}-${Math.random().toString(36).slice(2, 6)}`,
        kind: 'pond',
        label: `Pond −0.8m (${addedCells.length}c)`,
        cells: addedCells,
      });
    }
    state.staticVectorsDirty = true;
    updateInterventionBar();
    renderScenarioObjects();
    renderFloodCanvas(false);
    return;
  }

  if (state.tool === 'xsection') {
    if (state.xsecPts.length >= 2) state.xsecPts = [];
    state.xsecPts.push({ col: hit.col, row: hit.row });
    state.staticVectorsDirty = true;
    if (state.xsecPts.length === 2) renderCrossSectionInspector();
    renderFloodCanvas(false);
    return;
  }

  if (state.tool !== 'inspect') return;
  state.selectedCell = { col: hit.col, row: hit.row };
  renderHydrographInspector();
}

function updateFloodPinBar() {
  const bar = $('floodpin-bar');
  if (!bar) return;
  const n = (state.observedGauges || []).length;
  $('fp-count').textContent = String(n);
  bar.classList.toggle('hidden', n === 0 && state.tool !== 'floodpin');
}

function fmtSimOffset(sec, totalSec) {
  if (!Number.isFinite(sec) || sec < 0) return '—';
  if (state.spanHours > 0 && totalSec > 0) {
    const realHrs = (sec / totalSec) * state.spanHours;
    if (realHrs >= 24) {
      const d = Math.floor(realHrs / 24);
      const h = Math.round(realHrs % 24);
      return `+${d}d ${h}h`;
    }
    return `+${realHrs.toFixed(1)}h`;
  }
  return `+${fmtMMSS(sec)}`;
}

function computeRecessionSummary(idx, thresholdM, framesOverride) {
  const frames = framesOverride || state.frames;
  if (!frames || frames.length < 2) return { label: '—', receded: false, endDepth: 0 };
  const totalSec = Math.max(1, frames[frames.length - 1].time_s || 1);
  let peakIdx = -1;
  let peakVal = 0;
  for (let i = 0; i < frames.length; i++) {
    const d = frames[i].depth[idx] || 0;
    if (d > peakVal) {
      peakVal = d;
      peakIdx = i;
    }
  }
  const endDepth = frames[frames.length - 1].depth[idx] || 0;
  if (peakVal < thresholdM) return { label: 'Dry', receded: true, endDepth };
  for (let i = Math.max(0, peakIdx); i < frames.length; i++) {
    if ((frames[i].depth[idx] || 0) < thresholdM) {
      return {
        label: `Recedes ${fmtSimOffset(frames[i].time_s, totalSec)}`,
        receded: true,
        endDepth,
      };
    }
  }
  return {
    label: `Still flooded (${fmtDepth(endDepth, 2)})`,
    receded: false,
    endDepth,
  };
}

function lookupPointAcrossBasins(lon, lat) {
  const tryGrid = (grid, frames, basinId, rainGrid) => {
    const meta = grid?.metadata;
    if (!meta || !frames?.length) return null;
    const [minLon, minLat, maxLon, maxLat] = meta.wgs84_bounds;
    if (lon < minLon || lon > maxLon || lat < minLat || lat > maxLat) return null;
    const fx = Math.min(meta.cols - 1, Math.max(0, ((lon - minLon) / (maxLon - minLon)) * meta.cols - 0.5));
    const fy = Math.min(meta.rows - 1, Math.max(0, ((lat - minLat) / (maxLat - minLat)) * meta.rows - 0.5));
    const col = Math.min(meta.cols - 1, Math.max(0, Math.round(fx)));
    const row = Math.min(meta.rows - 1, Math.max(0, Math.round(fy)));
    const idx = row * meta.cols + col;
    return { grid, frames, basinId, rainGrid: rainGrid || null, col, row, fx, fy, idx, active: Boolean(meta.active_mask[idx]) };
  };
  let best = null;
  let bestDepth = -1;
  let bestPeak = -1;
  let bestDx = Infinity;
  let bestIsUrban = false;
  let fallback = null;
  const scoreHit = (hit) => {
    const fIdx = Math.min(state.frameIdx, hit.frames.length - 1);
    const meta = hit.grid.metadata;
    const cur = sampleBilinear(hit.frames[fIdx]?.depth, meta.active_mask, meta.cols, meta.rows, hit.fx, hit.fy) ?? 0;
    const pk = sampleBilinear(hit.grid?.envelope?.max_depth_m, meta.active_mask, meta.cols, meta.rows, hit.fx, hit.fy) ?? 0;
    return [cur, pk];
  };
  if (state.profile === 'public' && state.liveOverlays.size > 0) {
    for (const [basinId, ov] of state.liveOverlays.entries()) {
      const hit = tryGrid(ov.grid, ov.frames, basinId, ov.rainGrid);
      if (hit && hit.active) {
        const [cur, pk] = scoreHit(hit);
        const ovDx = Number.isFinite(ov.dx_m) ? ov.dx_m : (Number(ov.grid?.metadata?.dx_m) || 500);
        const ovUrban = ov.tier === 'urban-2d' || ovDx <= 100;
        let wins = false;
        if (!best) {
          wins = true;
        } else if (ovUrban !== bestIsUrban) {
          wins = ovUrban;
        } else if (ovDx < bestDx * 0.5) {
          wins = true;
        } else if (bestDx < ovDx * 0.5) {
          wins = false;
        } else {
          wins = cur > bestDepth + 1e-6 || (Math.abs(cur - bestDepth) <= 1e-6 && pk > bestPeak);
        }
        if (wins) {
          best = hit;
          bestDepth = cur;
          bestPeak = pk;
          bestDx = ovDx;
          bestIsUrban = ovUrban;
        }
      } else if (hit && !fallback) {
        fallback = hit;
      }
    }
    if (best) return best;
  }
  const primaryRain = state.liveOverlays.get(state.liveBasinId)?.rainGrid || state.spatialRainGrid || null;
  const primary = tryGrid(state.grid, state.frames, state.liveBasinId, primaryRain);
  if (primary && primary.active) return primary;
  return fallback || primary;
}

function dropLivePinAt(lon, lat) {
  state.verdictTarget = { lon, lat };
  renderSiteVerdict(false);
}

function clearLivePin() {
  setPinDropMode(false);
  state.verdictTarget = null;
  if ($('site-verdict')) $('site-verdict').classList.add('hidden');
  if (state.verdictMarker) {
    state.verdictMarker.remove();
    state.verdictMarker = null;
  }
}

function renderSiteVerdict(isFrameTick = false) {
  const card = $('site-verdict');
  if (!card || !state.verdictTarget) return;
  const { lat, lon } = state.verdictTarget;
  const hit = lookupPointAcrossBasins(lon, lat);
  if ($('inspector')) $('inspector').classList.add('hidden');
  card.classList.remove('hidden');

  const placePinMarker = (color) => {
    if (!map || typeof maplibregl === 'undefined') return;
    if (isFrameTick && state.verdictMarker) return;
    if (state.verdictMarker) state.verdictMarker.remove();
    const el = document.createElement('div');
    el.className = 'arus-dropped-pin';
    el.innerHTML = pushpinSvg(color, 28, 40);
    const m = new maplibregl.Marker({ element: el, anchor: 'bottom', draggable: true }).setLngLat([lon, lat]).addTo(map);
    let lastDragTs = 0;
    m.on('drag', () => {
      const now = performance.now();
      if (now - lastDragTs < 60) return;
      lastDragTs = now;
      const p = m.getLngLat();
      state.verdictTarget = { lon: p.lng, lat: p.lat };
      renderSiteVerdict(true);
    });
    m.on('dragend', () => {
      const p = m.getLngLat();
      state.verdictTarget = { lon: p.lng, lat: p.lat };
      renderSiteVerdict(false);
    });
    state.verdictMarker = m;
  };

  const coordText = `${lat.toFixed(5)}, ${lon.toFixed(5)}`;
  const svCoordsEl = $('sv-coords');
  if (svCoordsEl) {
    svCoordsEl.textContent = coordText;
    svCoordsEl.onclick = () => {
      if (navigator.clipboard?.writeText) {
        navigator.clipboard.writeText(coordText).then(() => {
          svCoordsEl.textContent = `${coordText} · Copied`;
          setTimeout(() => {
            if (svCoordsEl.textContent.startsWith(coordText)) svCoordsEl.textContent = coordText;
          }, 1200);
        }).catch(() => {});
      }
    };
  }

  const hasBasin = Boolean(hit && hit.active && hit.grid && Array.isArray(hit.frames) && hit.frames.length);
  const grid = hasBasin ? hit.grid : null;
  const frames = hasBasin ? hit.frames : [];
  const idx = hasBasin ? hit.idx : 0;
  const meta = grid ? grid.metadata : null;
  const env = grid ? grid.envelope : null;
  const ffeM = parseFloat($('sv-ffe-select')?.value || '0') || 0;
  if ($('sv-ffe-val')) $('sv-ffe-val').textContent = ffeM > 0.01 ? `+${ffeM.toFixed(1)} m` : '0.0 m';
  const fIdx = hasBasin ? Math.min(state.frameIdx, frames.length - 1) : 0;
  const rawNowM = hasBasin
    ? ((Number.isFinite(hit.fx) && Number.isFinite(hit.fy)
      ? sampleBilinear(frames[fIdx]?.depth, meta.active_mask, meta.cols, meta.rows, hit.fx, hit.fy)
      : null) ?? (frames[fIdx]?.depth?.[idx] || 0))
    : 0;
  const rawPeakM = hasBasin
    ? ((Number.isFinite(hit.fx) && Number.isFinite(hit.fy)
      ? sampleBilinear(env.max_depth_m, meta.active_mask, meta.cols, meta.rows, hit.fx, hit.fy)
      : null) ?? (env.max_depth_m[idx] || 0))
    : 0;
  const cut = state.displayPrefs.depthCutoffM || 0.08;
  const isNowWet = rawNowM >= cut;
  const isFlooded = rawPeakM >= cut;
  const netM = isFlooded ? Math.max(0, rawPeakM - ffeM) : 0;
  const totalSec = hasBasin ? Math.max(1, frames[frames.length - 1].time_s || 1) : 1;
  const recInfo = hasBasin ? computeRecessionSummary(idx, env.threshold_m || 0.15, frames) : { label: 'Clear' };

  let lvl = 'low';
  const targetMs = typeof getCurrentFrameEpochMs === 'function' ? getCurrentFrameEpochMs() : Date.now();
  const obsRain = (typeof sampleObservedRainAt === 'function') ? sampleObservedRainAt(lon, lat, targetMs) : null;
  const globalRain = (typeof sampleGlobalRainMmHr === 'function')
    ? sampleGlobalRainMmHr(lon, lat)
    : null;
  const pointRain = (obsRain !== null && Number.isFinite(obsRain))
    ? obsRain
    : ((globalRain !== null && Number.isFinite(globalRain))
        ? globalRain
        : (hasBasin ? samplePointRainMmHr(hit.rainGrid, grid.metadata.wgs84_bounds, lon, lat) : 0));
  const activeFfr = (typeof findActiveFlashFloodAlertAt === 'function')
    ? findActiveFlashFloodAlertAt(lon, lat)
    : null;
  const pointFfi = activeFfr
    ? activeFfr.peakFfi
    : ((typeof sampleFlashFloodIndex === 'function') ? sampleFlashFloodIndex(lon, lat) : null);
  const ff1Hit = (typeof sampleFf1DepthAt === 'function') ? sampleFf1DepthAt(lon, lat, targetMs) : null;
  const ff1DepthM = ff1Hit ? ff1Hit.depthM : 0;
  const ff1PeakM = ff1Hit ? Math.max(ff1DepthM, ff1Hit.cellPeakM || 0) : 0;
  // Compute local flood rate of change (m/hr) from previous (-1h) -> now -> future (+1h) for trend chevrons
  const fPrevIdx = hasBasin ? Math.max(0, fIdx - 1) : 0;
  const fNextIdx = hasBasin ? Math.min(frames.length - 1, fIdx + 1) : 0;
  const rawPrevM = hasBasin
    ? ((Number.isFinite(hit.fx) && Number.isFinite(hit.fy)
      ? sampleBilinear(frames[fPrevIdx]?.depth, meta.active_mask, meta.cols, meta.rows, hit.fx, hit.fy)
      : null) ?? (frames[fPrevIdx]?.depth?.[idx] || 0))
    : 0;
  const rawNextM = hasBasin
    ? ((Number.isFinite(hit.fx) && Number.isFinite(hit.fy)
      ? sampleBilinear(frames[fNextIdx]?.depth, meta.active_mask, meta.cols, meta.rows, hit.fx, hit.fy)
      : null) ?? (frames[fNextIdx]?.depth?.[idx] || 0))
    : 0;
  const ff1PrevM = (typeof sampleFf1DepthAt === 'function') ? (sampleFf1DepthAt(lon, lat, targetMs - 3 * 3600_000)?.depthM || 0) : 0;
  const ff1NextM = (typeof sampleFf1DepthAt === 'function') ? (sampleFf1DepthAt(lon, lat, targetMs + 3 * 3600_000)?.depthM || 0) : 0;
  const dtHrF1 = hasBasin ? Math.max(1.0, ((frames[fNextIdx]?.time_s || 0) - (frames[fPrevIdx]?.time_s || 0)) / 3600.0) : 1.0;
  const f1Rate = hasBasin ? ((rawNextM - rawPrevM) / dtHrF1) : 0;
  let ff1Rate = (ff1NextM - ff1PrevM) / 6.0;
  // Fallback when adjacent FF1 frames are not yet lazily inflated: use patch frame peak_depth_m envelope trend
  if (Math.abs(ff1Rate) < 1e-4 && ff1Hit && ff1DepthM >= cut) {
    const patch = (overlayState.ff1Patches || []).find((p) => p.name === ff1Hit.name);
    if (patch && Array.isArray(patch.frames) && patch.frames.length >= 2) {
      const pkAt = (ms) => {
        let best = patch.frames[0];
        let bd = Math.abs(best.timeMs - ms);
        for (const fr of patch.frames) {
          const d = Math.abs(fr.timeMs - ms);
          if (d < bd) { bd = d; best = fr; }
        }
        return best.peakDepthM || 0;
      };
      const pNow = Math.max(0.15, pkAt(targetMs));
      const pPrev = pkAt(targetMs - 6 * 3600_000);
      const pNext = pkAt(targetMs + 6 * 3600_000);
      ff1Rate = ((pNext - pPrev) / 12.0) * Math.min(1.5, ff1DepthM / pNow);
    }
  }
  const trendRateMHr = Math.abs(ff1Rate) >= Math.abs(f1Rate) ? ff1Rate : f1Rate;
  const locCtx = (typeof classifyPinLocationContext === 'function') ? classifyPinLocationContext(lon, lat) : { kind: 'land', featureName: '' };

  // Unified CF1 = combined physical water (F1 river + FF1 30m pluvial)
  const cf1DepthM = Math.max(rawNowM, ff1DepthM);
  const cf1PeakM = Math.max(rawPeakM, ff1PeakM);
  const shownGroundM = state.envelopeMode ? cf1PeakM : cf1DepthM;
  const shownNetM = Math.max(0, shownGroundM - ffeM);
  const cf1NetM = Math.max(0, cf1PeakM - ffeM);
  const contributors = [];
  const riverW = (state.envelopeMode ? rawPeakM : rawNowM) >= cut ? (state.envelopeMode ? rawPeakM : rawNowM) : (rawPeakM >= cut ? rawPeakM : 0);
  const flashW = (state.envelopeMode ? ff1PeakM : ff1DepthM) >= cut ? (state.envelopeMode ? ff1PeakM : ff1DepthM) : (ff1PeakM >= cut ? ff1PeakM : 0);
  const totDriverW = riverW + flashW;
  if (totDriverW > 0) {
    const flashPct = Math.round((flashW / totDriverW) * 100);
    const riverPct = 100 - flashPct;
    if (flashPct > 0) contributors.push(`Flash Flood ${flashPct}%`);
    if (riverPct > 0) contributors.push(`River Flood ${riverPct}%`);
  }
  if (obsRain !== null && obsRain >= 5.0) contributors.push(`Observed Rain (${fmtRain(obsRain, 1)})`);
  else if (pointRain >= 5.0) contributors.push(`Forecast Rain (${fmtRain(pointRain, 1)})`);
  if (ff1Hit && Number.isFinite(ff1Hit.s1Sat)) contributors.push(`Soil Moisture ${Math.round(ff1Hit.s1Sat * 100)}%`);
  if (activeFfr && ff1DepthM < cut) contributors.push(`Flash Flood ${resolveFlashFloodIbf(activeFfr).label}`);
  const contribText = contributors.length ? contributors.join(' · ') : 'None (Clear)';

  const isWaterChannel = locCtx.kind === 'river';
  const isDrain = locCtx.kind === 'drain';
  const isWaterbody = locCtx.kind === 'waterbody';
  const isCoastal = locCtx.kind === 'coastal';
  const isRoad = locCtx.kind === 'road';
  const riverXs = isWaterChannel ? getOrFetchRiverCrossSection(lon, lat, locCtx.featureName || '') : null;
  let nearGauge = null;
  if (isWaterChannel && riverXs && riverXs.found) {
    if (riverXs.bound_gauge_id) {
      const liveList = Array.isArray(overlayState.waterLevels?.stations) ? overlayState.waterLevels.stations : [];
      const hitG = liveList.find((s) => String(s.station_id || s.id || s.name) === String(riverXs.bound_gauge_id));
      if (hitG) {
        nearGauge = {
          ...hitG,
          distKm: Number.isFinite(Number(riverXs.bound_gauge_dist_km)) ? Number(riverXs.bound_gauge_dist_km) : 0,
          sameRiver: true,
          reachId: riverXs.reach_id,
        };
      }
    }
  } else if (isWaterChannel && riverXs && riverXs.found === false) {
    const rawName = (locCtx.featureName || '').trim();
    const isGeneric = /^(river|sungai|canal|drain|stream)$/i.test(rawName);
    nearGauge = findNearestRiverGauge(lon, lat, 0.35, isGeneric ? '' : rawName);
  }
  const fVx = frames[fIdx]?.vx?.[idx] || 0;
  const fVy = frames[fIdx]?.vy?.[idx] || 0;
  const flowSpeedMs = Math.hypot(fVx, fVy);
  const peakNote = (!state.envelopeMode && cf1PeakM > shownGroundM + 0.03)
    ? ` (5d peak ${fmtDepth(cf1PeakM, 2)})`
    : '';
  const hasLiveGauge = Boolean(nearGauge && Number.isFinite(nearGauge.level_m));

  let label = '';
  let msg = '';
  if (isWaterChannel) {
    const wwTitle = locCtx.featureName || (nearGauge?.river || nearGauge?.name) || (locCtx.kind === 'river' ? 'River Channel' : 'Waterway / Drain');
    if (hasLiveGauge) {
      const gSt = String(nearGauge.status || 'Normal');
      const gLo = gSt.toLowerCase();
      lvl = gLo === 'danger' || gLo === 'warning' ? 'danger' : (gLo === 'alert' ? 'moderate' : 'low');
      label = `${locCtx.kind === 'river' ? 'RIVER' : 'WATERWAY'} · ${gSt.toUpperCase()}`;
      const normTxt = Number.isFinite(nearGauge.normal_m) ? ` vs ${nearGauge.normal_m.toFixed(2)} m normal` : '';
      msg = `${wwTitle}: live gauge ${nearGauge.name} (${nearGauge.distKm.toFixed(1)} km) reads ${nearGauge.level_m.toFixed(2)} m${normTxt}.`;
    } else {
      const chDepth = Math.max(0, shownGroundM);
      const chStatus = chDepth >= 1.0 ? 'Danger' : (chDepth >= 0.5 ? 'Warning' : (chDepth >= 0.15 ? 'Alert' : 'Normal'));
      lvl = chDepth >= 0.50 ? 'danger' : (chDepth >= 0.15 || activeFfr ? 'moderate' : 'low');
      label = locCtx.kind === 'river' ? 'RIVER CHANNEL' : 'WATERWAY';
      msg = chDepth >= 0.05 ? `${wwTitle}: +${fmtDepth(chDepth, 2)} above bankfull.` : '';
    }
  } else if (isDrain) {
    const drName = locCtx.featureName || 'Stormwater Drain';
    const spd = flowSpeedMs;
    lvl = (spd >= 1.5 || shownGroundM >= 0.30) ? 'danger' : ((spd >= 0.6 || shownGroundM >= cut) ? 'moderate' : 'low');
    label = spd >= 1.5 ? 'SWIFT DRAIN FLOW' : (shownGroundM >= cut ? 'DRAIN SURCHARGE' : 'DRAIN / WATERWAY');
    msg = spd >= 1.5
      ? `${drName}: swift flow (${spd.toFixed(2)} m/s). Keep away from open drains and culverts.`
      : (shownGroundM >= cut ? `${drName}: surcharged (${fmtDepth(shownGroundM, 2)} overflow, ${spd.toFixed(2)} m/s).` : '');
  } else if (isWaterbody) {
    lvl = 'low';
    label = 'WATERBODY';
    msg = '';
  } else if (isCoastal) {
    lvl = 'low';
    label = 'TIDAL WATER';
    msg = '';
  } else if (isRoad) {
    const rdName = locCtx.featureName || 'Roadway';
    if (shownGroundM >= 0.30) {
      lvl = 'danger';
      label = 'ROAD FLOODED';
      msg = `${rdName}: ${fmtDepth(shownGroundM, 2)} on road${peakNote}. Do not drive through floodwater.`;
    } else if (shownGroundM >= cut) {
      lvl = 'moderate';
      label = 'ROAD PONDING';
      msg = `${rdName}: ${fmtDepth(shownGroundM, 2)} surface ponding${peakNote}. Drive slowly.`;
    } else {
      lvl = 'low';
      label = '';
      msg = '';
    }
  } else if (shownNetM >= 0.30 || (state.envelopeMode && cf1NetM >= 0.30)) {
    lvl = 'danger';
    const hasRiver = (state.envelopeMode ? rawPeakM : rawNowM) >= cut;
    const hasFlash = (state.envelopeMode ? ff1PeakM : ff1DepthM) >= cut;
    label = (hasRiver && hasFlash) ? 'COMPOUND FLOOD' : (hasFlash ? 'FLASH FLOOD' : 'RIVER FLOOD');
    msg = `Water reaches ${fmtDepth(shownNetM, 2)} above floor (${fmtDepth(shownGroundM, 2)} ground)${peakNote}. Move vehicles to high ground.`;
  } else if (shownNetM >= 0.15 || (state.envelopeMode && cf1NetM >= 0.15)) {
    lvl = 'moderate';
    const hasFlash = (state.envelopeMode ? ff1PeakM : ff1DepthM) >= cut;
    label = hasFlash ? 'FLASH PONDING' : 'WATCH';
    msg = `Water reaches ${fmtDepth(shownNetM, 2)} above floor (${fmtDepth(shownGroundM, 2)} ground)${peakNote}. Move parked vehicles.`;
  } else if (shownNetM >= cut || cf1NetM >= cut) {
    lvl = 'moderate';
    label = 'WATCH';
    msg = shownNetM >= cut
      ? `Shallow ponding up to ${fmtDepth(shownNetM, 2)} above floor (${fmtDepth(shownGroundM, 2)} ground)${peakNote}.`
      : `Forecast peak ${fmtDepth(cf1NetM, 2)} above floor (${fmtDepth(cf1PeakM, 2)} ground).`;
  } else if (activeFfr && resolveFlashFloodIbf(activeFfr).ibfTier === 'red') {
    lvl = 'danger';
    label = 'FLASH FLOOD EMERGENCY';
    msg = `Intense rainfall (${fmtRain(activeFfr.peakMmHr, 1)}). Expect rapid street and drain ponding.`;
  } else if (activeFfr || (pointFfi !== null && pointFfi >= 1.0 && pointRain >= 5.0)) {
    lvl = 'moderate';
    const ibfLabel = activeFfr ? resolveFlashFloodIbf(activeFfr).label.toUpperCase() : 'ADVISORY';
    label = `FLASH FLOOD ${ibfLabel}`;
    const rateTxt = activeFfr ? fmtRain(activeFfr.peakMmHr, 1) : fmtRain(pointRain, 1);
    msg = `${pointRain >= 10.0 || (activeFfr && activeFfr.peakMmHr >= 10.0) ? 'Heavy rain' : 'Sustained rain'} (${rateTxt}). Avoid low-lying roads and underpasses.`;
  } else if (pointRain >= 10.0) {
    lvl = 'low';
    label = 'HEAVY RAIN';
    msg = '';
  }

  const svBadgeEl = $('sv-badge');
  if (svBadgeEl) {
    if (label) {
      svBadgeEl.className = `lm-badge ${lvl}`;
      svBadgeEl.textContent = label;
      svBadgeEl.classList.remove('hidden');
    } else {
      svBadgeEl.classList.add('hidden');
    }
  }
  const svSumEl = $('sv-summary');
  if (svSumEl) {
    svSumEl.textContent = msg;
    svSumEl.classList.toggle('hidden', !msg);
  }
  if (!isFrameTick) {
    const isNamedRiver = locCtx.kind === 'river' && Boolean(locCtx.featureName);
    const coordLabel = `${lat.toFixed(4)}°, ${lon.toFixed(4)}°`;
    $('sv-title').textContent = isNamedRiver ? locCtx.featureName : coordLabel;
    $('sv-title').title = coordLabel;
    const revKey = isNamedRiver
      ? `rev-area:${lat.toFixed(4)},${lon.toFixed(4)}`
      : `rev:${lat.toFixed(4)},${lon.toFixed(4)}`;
    const cachedPlace = readNominatimCache(revKey);
    if (cachedPlace) {
      $('sv-title').textContent = isNamedRiver ? `${locCtx.featureName} · ${cachedPlace}` : cachedPlace;
      $('sv-title').title = coordLabel;
    } else {
      fetch(`https://nominatim.openstreetmap.org/reverse?format=json&zoom=16&lat=${lat.toFixed(5)}&lon=${lon.toFixed(5)}`)
        .then((r) => (r.ok ? r.json() : null))
        .then((data) => {
          const a = data?.address || {};
          let place = '';
          if (isNamedRiver) {
            place = a.town || a.city || a.county || a.state_district || a.state || '';
          } else {
            const primary = a.road || a.neighbourhood || a.suburb || a.village || a.town || a.city;
            const secondary = a.suburb || a.town || a.city || a.state;
            place = primary && secondary && primary !== secondary ? `${primary}, ${secondary}` : (primary || secondary || '');
          }
          if (place) {
            writeNominatimCache(revKey, place);
            if (state.verdictTarget && Math.abs(state.verdictTarget.lat - lat) < 1e-5 && Math.abs(state.verdictTarget.lon - lon) < 1e-5) {
              $('sv-title').textContent = isNamedRiver ? `${locCtx.featureName} · ${place}` : place;
              $('sv-title').title = coordLabel;
            }
          }
        })
        .catch(() => {});
    }
  }
  const color = lvl === 'danger' ? '#e11d48' : lvl === 'moderate' ? '#d97706' : '#0284c7';
  placePinMarker(color);
  const nowDisp = isNowWet ? fmtDepth(rawNowM, 2) : (rawNowM > 0.005 ? fmtDepth(rawNowM, 2) : '0.00 m');
  const peakDisp = isFlooded ? fmtDepth(rawPeakM, 2) : `< ${Math.round(cut * 100)} cm`;
  const padBtn = $('btn-sv-raise');
  if (padBtn) padBtn.style.display = state.profile === 'public' ? 'none' : '';
  const statusDisp = isFlooded
    ? recInfo.label
    : (activeFfr ? resolveFlashFloodIbf(activeFfr).shortLabel : (pointRain >= 2.0 ? 'Raining' : 'Clear'));
  const isFfrOnly = !isFlooded && ff1DepthM < cut && Boolean(activeFfr || (pointFfi !== null && pointFfi >= 0.8));
  const svActionsEl = $('sv-actions');
  const svRiverGaugeEl = $('sv-river-gauge');
  const svStatsEl = $('sv-stats');
  if (isWaterChannel) {
    const wwType = locCtx.kind === 'river' ? 'River' : 'Waterway';
    const wwName = locCtx.featureName || (riverXs?.river_name && riverXs.river_name !== 'River' ? riverXs.river_name : '') || (nearGauge?.river || nearGauge?.name) || wwType;
    const hasRiverData = hasLiveGauge || Boolean(riverXs && riverXs.found);
    const riverOverbankM = Math.max(0, state.envelopeMode ? rawPeakM : rawNowM);
    if (svActionsEl) svActionsEl.classList.add('hidden');
    if (svStatsEl) svStatsEl.classList.add('hidden');
    if (svRiverGaugeEl) {
      const unmonNote = !hasRiverData
        ? (riverXs === null
          ? `<div class="sv-xs-foot"><span class="sv-xs-meta">${_escShelter(wwName)} · Checking river telemetry…</span></div>`
          : `<div class="sv-xs-foot"><span class="sv-xs-meta">${_escShelter(wwName)} · No river level monitoring in this region</span></div>`)
        : '';
      svRiverGaugeEl.innerHTML = buildRiverCrossSectionSvg({
        wwName,
        nearGauge: hasLiveGauge ? nearGauge : null,
        riverXs: hasRiverData ? riverXs : null,
        overbankM: riverOverbankM,
        rainMmHr: pointRain,
        obsRain,
      }) + unmonNote;
      svRiverGaugeEl.classList.remove('hidden');
    }
  } else if (isDrain) {
    if (svActionsEl) svActionsEl.classList.add('hidden');
    if (svStatsEl) svStatsEl.classList.add('hidden');
    if (svRiverGaugeEl) {
      svRiverGaugeEl.innerHTML = buildDrainCrossSectionSvg({
        name: locCtx.featureName || 'Stormwater Drain',
        speedMs: flowSpeedMs,
        overflowM: Math.max(0, shownGroundM),
        rainMmHr: pointRain,
        obsRain,
        cut,
      });
      svRiverGaugeEl.classList.remove('hidden');
    }
  } else if (isWaterbody) {
    if (svActionsEl) svActionsEl.classList.add('hidden');
    if (svStatsEl) svStatsEl.classList.add('hidden');
    if (svRiverGaugeEl) {
      const wb = getOrFetchWaterbody(lon, lat);
      svRiverGaugeEl.innerHTML = buildWaterbodyCrossSectionSvg({
        name: (wb && wb.found && wb.name) ? wb.name : (locCtx.featureName || ''),
        kind: (wb && wb.found && wb.kind) ? wb.kind : 'waterbody',
        areaHa: (wb && wb.found && Number.isFinite(Number(wb.area_ha))) ? Number(wb.area_ha) : null,
        areaKm2: (wb && wb.found && Number.isFinite(Number(wb.area_km2))) ? Number(wb.area_km2) : null,
        perimeterM: (wb && wb.found && Number.isFinite(Number(wb.perimeter_m))) ? Number(wb.perimeter_m) : null,
        wseM: (wb && wb.found && Number.isFinite(Number(wb.wse_m))) ? Number(wb.wse_m) : null,
        depthM: (wb && wb.found && wb.depth_m !== null && Number.isFinite(Number(wb.depth_m))) ? Number(wb.depth_m) : null,
        rainMmHr: pointRain,
        obsRain,
      });
      svRiverGaugeEl.classList.remove('hidden');
    }
  } else if (isCoastal) {
    if (svActionsEl) svActionsEl.classList.add('hidden');
    if (svRiverGaugeEl) svRiverGaugeEl.classList.add('hidden');
    if (svStatsEl) {
      svStatsEl.classList.remove('hidden');
      svStatsEl.innerHTML = `
      <div class="mini-stat"><div class="mini-k">Feature</div><div class="mini-v">${_escShelter(locCtx.featureName || 'Coastal Water')}</div></div>
      <div class="mini-stat"><div class="mini-k">Status</div><div class="mini-v">Tidal / Estuarine</div></div>
      <div class="mini-stat"><div class="mini-k">${obsRain !== null ? 'Observed Rain' : 'Rainfall'}</div><div class="mini-v">${fmtRain(pointRain, 1)}</div></div>
      <div class="mini-stat"><div class="mini-k">Advisory</div><div class="mini-v">Monitor tide & surge</div></div>
    `;
    }
  } else if (isRoad) {
    if (svActionsEl) svActionsEl.classList.add('hidden');
    if (svStatsEl) svStatsEl.classList.add('hidden');
    if (svRiverGaugeEl) {
      svRiverGaugeEl.innerHTML = buildLandImpactCrossSectionSvg({
        title: locCtx.featureName || 'Roadway',
        depthM: shownGroundM,
        peakM: cf1PeakM,
        ffeM: 0,
        isRoad: true,
        rainMmHr: pointRain,
        obsRain,
        s1Sat: ff1Hit && Number.isFinite(ff1Hit.s1Sat) ? ff1Hit.s1Sat : null,
        s1ApiMm: ff1Hit && Number.isFinite(ff1Hit.s1ApiMm) ? ff1Hit.s1ApiMm : null,
        envelopeMode: state.envelopeMode,
        cut,
        trendRateMHr,
      });
      svRiverGaugeEl.classList.remove('hidden');
    }
  } else {
    if (svActionsEl) svActionsEl.classList.remove('hidden');
    if (svStatsEl) svStatsEl.classList.add('hidden');
    if (svRiverGaugeEl) {
      svRiverGaugeEl.innerHTML = buildLandImpactCrossSectionSvg({
        title: 'Flood Impact Cross-Section',
        depthM: shownGroundM,
        peakM: cf1PeakM,
        ffeM,
        isRoad: false,
        rainMmHr: pointRain,
        obsRain,
        s1Sat: ff1Hit && Number.isFinite(ff1Hit.s1Sat) ? ff1Hit.s1Sat : null,
        s1ApiMm: ff1Hit && Number.isFinite(ff1Hit.s1ApiMm) ? ff1Hit.s1ApiMm : null,
        envelopeMode: state.envelopeMode,
        cut,
        trendRateMHr,
      });
      svRiverGaugeEl.classList.remove('hidden');
    }
  }
  if (svRiverGaugeEl) {
    const rainOutlookHtml = buildRainOutlook24hHtml(lon, lat, targetMs, pointRain);
    if (rainOutlookHtml) {
      if (isCoastal) {
        svRiverGaugeEl.innerHTML = rainOutlookHtml;
        svRiverGaugeEl.classList.remove('hidden');
      } else {
        svRiverGaugeEl.insertAdjacentHTML('beforeend', rainOutlookHtml);
      }
    }
    if (!svRiverGaugeEl._roClickBound) {
      svRiverGaugeEl._roClickBound = true;
      svRiverGaugeEl.addEventListener('click', (ev) => {
        const bar = ev.target && ev.target.closest ? ev.target.closest('.sv-ro-bar') : null;
        if (!bar) return;
        const ms = Number(bar.getAttribute('data-epoch-ms'));
        if (Number.isFinite(ms)) jumpTimelineToEpochMs(ms);
      });
    }
  }
  if (true) {
    // Location-specific card already rendered above (River / Waterbody / Coastal / Road / Building)
  } else if (cf1PeakM >= cut) {
    const depthLabel = state.envelopeMode ? 'Peak Depth (5d)' : 'Flood Depth';
    const cf1Disp = shownGroundM >= 0.01 ? fmtDepth(shownGroundM, 2) : '< 1 cm';
    const s1Txt = (ff1Hit && Number.isFinite(ff1Hit.s1Sat)) ? `${Math.round(ff1Hit.s1Sat * 100)}% (API ${Math.round(ff1Hit.s1ApiMm || 0)} mm)` : statusDisp;
    $('sv-stats').innerHTML = `
      <div class="mini-stat"><div class="mini-k">${depthLabel}</div><div class="mini-v" style="color:${lvl === 'danger' ? '#dc2626' : '#d97706'}">${cf1Disp}</div></div>
      <div class="mini-stat"><div class="mini-k">Above Floor</div><div class="mini-v">${fmtDepth(shownNetM, 2)}</div></div>
      <div class="mini-stat"><div class="mini-k">${obsRain !== null ? 'Observed Rain' : 'Rainfall'}</div><div class="mini-v">${fmtRain(pointRain, 1)}</div></div>
      <div class="mini-stat"><div class="mini-k">${ff1Hit ? 'Soil Moisture' : 'Status'}</div><div class="mini-v">${s1Txt}</div></div>
      <div class="mini-stat mini-stat-wide"><div class="mini-k">Drivers</div><div class="mini-v">${_escShelter(contribText)}</div></div>
    `;
  } else if (isFfrOnly) {
    const activeIbf = activeFfr ? resolveFlashFloodIbf(activeFfr) : null;
    const ffrColor = (activeIbf?.ibfTier === 'red' || (pointFfi || 0) >= 1.2)
      ? '#dc2626'
      : (activeIbf?.ibfTier === 'amber' ? '#ea580c' : '#a16207');
    const ffrTier = activeIbf ? activeIbf.label : ((pointFfi || 0) >= 1.2 ? 'Red Emergency' : 'Yellow Advisory');
    const p3hDisp = activeFfr && Number.isFinite(activeFfr.peakP3h) ? `${activeFfr.peakP3h.toFixed(0)} mm` : '—';
    const radDisp = activeFfr && Number.isFinite(activeFfr.radiusKm) ? `~${Math.round(activeFfr.radiusKm)} km` : 'Local';
    $('sv-stats').innerHTML = `
      <div class="mini-stat"><div class="mini-k">Flash Flood Alert</div><div class="mini-v" style="color:${ffrColor}">${ffrTier}</div></div>
      <div class="mini-stat"><div class="mini-k">${obsRain !== null ? 'Observed Rain' : 'Rainfall'}</div><div class="mini-v">${fmtRain(pointRain, 1)}</div></div>
      <div class="mini-stat"><div class="mini-k">3h Total</div><div class="mini-v">${p3hDisp}</div></div>
      <div class="mini-stat"><div class="mini-k">Alert Radius</div><div class="mini-v">${radDisp}</div></div>
      <div class="mini-stat mini-stat-wide"><div class="mini-k">Drivers</div><div class="mini-v">${_escShelter(contribText)}</div></div>
    `;
  } else {
    $('sv-stats').innerHTML = `
      <div class="mini-stat"><div class="mini-k">Flood Depth</div><div class="mini-v">${nowDisp}</div></div>
      <div class="mini-stat"><div class="mini-k">Peak (5d)</div><div class="mini-v">${peakDisp}</div></div>
      <div class="mini-stat"><div class="mini-k">${obsRain !== null ? 'Observed Rain' : 'Rainfall'}</div><div class="mini-v">${fmtRain(pointRain, 1)}</div></div>
      <div class="mini-stat"><div class="mini-k">Status</div><div class="mini-v">${statusDisp}</div></div>
      <div class="mini-stat mini-stat-wide"><div class="mini-k">Drivers</div><div class="mini-v">${_escShelter(contribText)}</div></div>
    `;
  }
}

function buildDrainCrossSectionSvg({ name, speedMs, overflowM, rainMmHr, obsRain, cut }) {
  const W = 324, H = 152;
  const spd = Math.max(0, Number.isFinite(speedMs) ? speedMs : 0);
  const ov = Math.max(0, Number.isFinite(overflowM) ? overflowM : 0);
  const rMm = Math.max(0, Number.isFinite(rainMmHr) ? rainMmHr : 0);
  const isSurcharged = ov >= cut;

  // Classify flow speed (m/s)
  let spdLabel = 'Calm / Slow';
  let stColor = '#0284c7';
  let wTop = 'rgba(56,189,248,0.52)', wBot = 'rgba(2,132,199,0.82)';
  if (spd >= 2.0) {
    spdLabel = 'Swift / Hazardous'; stColor = '#dc2626'; wTop = 'rgba(239,68,68,0.62)'; wBot = 'rgba(185,28,28,0.86)';
  } else if (spd >= 1.0) {
    spdLabel = 'Fast Flow'; stColor = '#ea580c'; wTop = 'rgba(249,115,22,0.58)'; wBot = 'rgba(194,65,12,0.84)';
  } else if (spd >= 0.35 || isSurcharged) {
    spdLabel = isSurcharged ? 'Surcharged' : 'Moderate Flow'; stColor = '#ca8a04'; wTop = 'rgba(234,179,8,0.55)'; wBot = 'rgba(161,98,7,0.82)';
  }

  // Concrete U-channel geometry
  const rimY = 46, bedY = 126;
  const wallL = 62, wallR = 210, wallT = 14;
  const midX = 0.5 * (wallL + wallR); // 136
  const fillFrac = isSurcharged ? 1.18 : Math.min(0.88, Math.max(0.18, 0.22 + spd * 0.28 + Math.min(0.35, rMm / 40.0)));
  const waterY = Math.max(20, bedY - fillFrac * (bedY - rimY));

  const waterSvg = waterY < rimY
    ? `<rect x="12" y="${waterY.toFixed(1)}" width="248" height="${(rimY - waterY).toFixed(1)}" fill="url(#svDrainWater)"/>
       <rect x="${wallL}" y="${rimY}" width="${wallR - wallL}" height="${bedY - rimY}" fill="url(#svDrainWater)"/>`
    : `<rect x="${wallL}" y="${waterY.toFixed(1)}" width="${wallR - wallL}" height="${(bedY - waterY).toFixed(1)}" fill="url(#svDrainWater)"/>`;

  // Velocity chevrons inside the water column scaled by flow speed
  const nChev = spd >= 1.5 ? 4 : (spd >= 0.6 ? 3 : (spd >= 0.15 ? 2 : 1));
  const chevY = Math.min(bedY - 14, Math.max(rimY + 12, 0.5 * (waterY + bedY)));
  let chevs = '';
  for (let i = 0; i < nChev; i++) {
    const cx = midX - (nChev - 1) * 14 + i * 28;
    chevs += `<polyline points="${cx - 5},${(chevY - 6).toFixed(1)} ${cx + 2},${chevY.toFixed(1)} ${cx - 5},${(chevY + 6).toFixed(1)}" fill="none" stroke="#ffffff" stroke-width="2.2" stroke-linecap="round" stroke-linejoin="round" opacity="0.9"/>`;
  }

  // Right-side flow speed meter (0.0 to 2.5 m/s)
  const spdPct = Math.min(1.0, spd / 2.5);
  const spdBarH = 74;
  const spdFillH = Math.max(4, spdPct * spdBarH);
  const spdBarY = bedY - spdFillH;

  const rainTxt = `${obsRain !== null ? 'Obs ' : ''}Rain ${fmtRain(rMm, 1)}`;
  const statusTxt = isSurcharged ? `Overflow +${fmtDepth(ov, 2)}` : 'In-drain';

  return `
    <div class="sv-xs-head">
      <span class="sv-xs-title">${_escShelter(name)}</span>
      <span class="sv-xs-status" style="color:${stColor}">${spd.toFixed(2)} m/s · ${spdLabel}</span>
    </div>
    <svg class="sv-xs-svg" viewBox="0 0 ${W} ${H}" role="img" aria-label="Waterway drain cross-section flow speed ${spd.toFixed(2)} m/s">
      <defs>
        <linearGradient id="svDrainWater" x1="0" y1="0" x2="0" y2="1">
          <stop offset="0%" stop-color="${wTop}"/>
          <stop offset="100%" stop-color="${wBot}"/>
        </linearGradient>
      </defs>
      ${waterSvg}
      <path d="M 12,${rimY} L ${wallL},${rimY} L ${wallL},${bedY} L ${wallR},${bedY} L ${wallR},${rimY} L 260,${rimY} L 260,${H - 12} L 12,${H - 12} Z" fill="#cbd5e1" stroke="#64748b" stroke-width="1.3"/>
      <rect x="${wallL - wallT}" y="${rimY}" width="${wallT}" height="${bedY - rimY + 10}" fill="#94a3b8" stroke="#475569" stroke-width="1"/>
      <rect x="${wallR}" y="${rimY}" width="${wallT}" height="${bedY - rimY + 10}" fill="#94a3b8" stroke="#475569" stroke-width="1"/>
      <rect x="${wallL - wallT}" y="${bedY}" width="${wallR - wallL + wallT * 2}" height="10" fill="#94a3b8" stroke="#475569" stroke-width="1"/>
      <line x1="${waterY < rimY ? 12 : wallL}" y1="${waterY.toFixed(1)}" x2="${waterY < rimY ? 260 : wallR}" y2="${waterY.toFixed(1)}" stroke="${stColor}" stroke-width="2"/>
      ${chevs}
      <rect x="${midX - 44}" y="${Math.max(10, waterY - 22).toFixed(1)}" width="88" height="17" rx="8.5" fill="${stColor}"/>
      <text x="${midX}" y="${(Math.max(10, waterY - 22) + 11.8).toFixed(1)}" text-anchor="middle" fill="#ffffff" font-size="9.2" font-weight="700">${spd.toFixed(2)} m/s</text>
      <text x="${midX}" y="${bedY + 21}" text-anchor="middle" fill="#475569" font-size="8.5" font-weight="600">Concrete Drain</text>
      <rect x="278" y="${bedY - spdBarH}" width="10" height="${spdBarH}" rx="5" fill="#e2e8f0" stroke="#cbd5e1" stroke-width="0.9"/>
      <rect x="278" y="${spdBarY.toFixed(1)}" width="10" height="${spdFillH.toFixed(1)}" rx="5" fill="${stColor}"/>
      <text x="293" y="${bedY - spdBarH + 6}" fill="#64748b" font-size="8" font-weight="600">2.5</text>
      <text x="293" y="${bedY - spdBarH * 0.5 + 3}" fill="#64748b" font-size="8">m/s</text>
      <text x="293" y="${bedY}" fill="#64748b" font-size="8">0.0</text>
    </svg>
    <div class="sv-xs-foot">
      <span class="sv-xs-meta">${statusTxt} · ${rainTxt}</span>
    </div>
  `;
}

function buildLandImpactCrossSectionSvg({
  title, depthM, peakM, ffeM, isRoad, rainMmHr, obsRain, s1Sat, s1ApiMm, envelopeMode, cut, trendRateMHr = 0,
}) {
  const W = 332, H = 162;
  const groundY = 130, topY = 18;
  const dNow = Math.max(0, Number.isFinite(depthM) ? depthM : 0);
  const dPeak = Math.max(dNow, Number.isFinite(peakM) ? peakM : 0);
  const rMm = Math.max(0, Number.isFinite(rainMmHr) ? rainMmHr : 0);
  const isWet = dNow >= cut;

  // Real architectural scale: 0.0 to 3.0 m (person = 1.70 m, sedan = 1.45 m, door = 2.05 m, house eave = 2.45 m+)
  const maxM = Math.max(3.0, Math.ceil((Math.max(dNow, dPeak, ffeM + 0.5) + 0.3) * 2) / 2);
  const pxPerM = (groundY - topY) / maxM;
  const yOf = (m) => groundY - Math.max(0, Math.min(maxM, m)) * pxPerM;

  const aboveFloorM = Math.max(0, dNow - ffeM);
  const isDanger = isRoad ? dNow >= 0.30 : aboveFloorM >= 0.30;
  const isWarn = isRoad ? (dNow >= cut && dNow < 0.30) : (dNow >= cut && aboveFloorM < 0.30);
  const stColor = isDanger ? '#dc2626' : (isWarn ? '#d97706' : '#0284c7');
  const wTop = isDanger ? 'rgba(239,68,68,0.42)' : (isWarn ? 'rgba(245,158,11,0.40)' : 'rgba(56,189,248,0.42)');
  const wBot = isDanger ? 'rgba(220,38,38,0.66)' : (isWarn ? 'rgba(217,119,6,0.58)' : 'rgba(2,132,199,0.66)');

  // Balanced Modern vector weather scene: cloud-driven rain columns behind scene objects (never crossing labels or scale)
  let wxLabel = 'Clear';
  let wxIconSvg = '';
  let skyTop = '#fef9c3', skyBot = '#f8fafc';
  let weatherSvg = '';
  const rainOverlaySvg = '';
  const buildRainBand = (x0, x1, yTop, yBot, slantX, nLines, colOp, lineOp) => {
    const poly = `<polygon points="${x0},${yTop} ${x1},${yTop} ${(x1 - slantX).toFixed(1)},${yBot} ${(x0 - slantX).toFixed(1)},${yBot}" fill="url(#svRainColGrad)" opacity="${colOp.toFixed(2)}"/>`;
    let lines = '';
    for (let i = 0; i < nLines; i++) {
      const frac = nLines > 1 ? (i + 0.5) / nLines : 0.5;
      const lx = x0 + (x1 - x0) * frac;
      const lenRatio = 0.72 + ((i % 3) * 0.11);
      const ly2 = yTop + (yBot - yTop) * lenRatio;
      const lx2 = lx - slantX * lenRatio;
      lines += `<line x1="${lx.toFixed(1)}" y1="${(yTop + 2).toFixed(1)}" x2="${lx2.toFixed(1)}" y2="${ly2.toFixed(1)}" stroke="#f1f5f9" stroke-width="1.15" stroke-linecap="round" opacity="${lineOp.toFixed(2)}"/>`;
    }
    return poly + lines;
  };
  if (rMm >= 0.2) {
    if (rMm >= 25.0) {
      wxLabel = 'Thunderstorm';
      skyTop = '#8fa3b8'; skyBot = '#cbd5e1';
      wxIconSvg = `<svg class="sv-wx-ico" viewBox="0 0 20 20" width="16" height="16" aria-hidden="true"><path d="M4.5,12.5 C2.8,12.5 1.8,11.3 1.8,9.8 C1.8,8.4 2.8,7.3 4.2,7.1 C4.8,5.1 6.7,3.8 8.9,3.8 C11.4,3.8 13.5,5.5 14,7.8 C15.7,8 17,9.3 17,11 C17,12.6 15.8,13.5 14.2,13.5 L4.5,13.5 Z" fill="#475569"/><polygon points="10.2,10.2 7.8,14.8 9.8,14.8 8.8,18.6 12.6,13.4 10.6,13.4" fill="#facc15" stroke="#ca8a04" stroke-width="0.45"/></svg>`;
      const band1 = buildRainBand(112, 166, 29, groundY - 2, 18, 7, 0.42, 0.78);
      const band2 = buildRainBand(194, 232, 30, groundY - 12, 14, 4, 0.30, 0.60);
      weatherSvg = `
        <g pointer-events="none">
          ${band1}
          ${band2}
          <path d="M 106,22 C 106,15.5 111.5,11 118,11 C 121.5,6.5 129.5,5.5 135.5,9 C 141,5.5 150,7.5 153,14 C 159,14 164,18 164,22.5 C 164,27 160.5,30 155,30 L 113,30 C 108.5,30 106,26.5 106,22 Z" fill="#475569"/>
          <path d="M 188,24 C 188,19 192,15 197,15 C 200,11 207,11 211,14 C 216,12 222,15 224,19 C 228,19 231,22 231,25.5 C 231,28.5 228,31 224,31 L 193,31 C 190,31 188,28 188,24 Z" fill="#64748b"/>
          <polygon points="139,28 132,42 138,42 134,54 146,38 140,38" fill="#facc15" stroke="#ca8a04" stroke-width="0.55"/>
        </g>`;
    } else if (rMm >= 10.0) {
      wxLabel = 'Heavy Rain';
      skyTop = '#b6c5d6'; skyBot = '#e2e8f0';
      wxIconSvg = `<svg class="sv-wx-ico" viewBox="0 0 20 20" width="16" height="16" aria-hidden="true"><path d="M4.5,12 C2.8,12 1.8,10.8 1.8,9.4 C1.8,8 2.8,6.9 4.2,6.7 C4.8,4.8 6.7,3.5 8.9,3.5 C11.4,3.5 13.5,5.2 14,7.5 C15.7,7.7 17,9 17,10.6 C17,12.1 15.8,13 14.2,13 L4.5,13 Z" fill="#64748b"/><line x1="6.5" y1="14.5" x2="5.2" y2="17.8" stroke="#0284c7" stroke-width="1.5" stroke-linecap="round"/><line x1="10.2" y1="14.5" x2="8.9" y2="18.2" stroke="#0284c7" stroke-width="1.5" stroke-linecap="round"/><line x1="13.8" y1="14.5" x2="12.5" y2="17.6" stroke="#0284c7" stroke-width="1.5" stroke-linecap="round"/></svg>`;
      const band1 = buildRainBand(114, 166, 29, groundY - 4, 16, 6, 0.34, 0.72);
      const band2 = buildRainBand(196, 232, 30, groundY - 16, 12, 3, 0.24, 0.55);
      weatherSvg = `
        <g pointer-events="none">
          ${band1}
          ${band2}
          <path d="M 108,22 C 108,16 113,11.5 119.5,11.5 C 123,7 130.5,6 136.5,9.5 C 142,6 150.5,8 153.5,14.5 C 159,14.5 163.5,18.5 163.5,23 C 163.5,27 160,30 155,30 L 115,30 C 110.5,30 108,26.5 108,22 Z" fill="#64748b"/>
          <path d="M 190,24.5 C 190,19.5 194,16 199,16 C 202,12 208.5,12 212.5,15 C 217,13 223,16 225,20 C 229,20 232,23 232,26 C 232,29 229,31 225,31 L 195,31 C 192,31 190,28.5 190,24.5 Z" fill="#94a3b8"/>
        </g>`;
    } else if (rMm >= 2.5) {
      wxLabel = 'Moderate Rain';
      skyTop = '#d1e3f6'; skyBot = '#f1f5f9';
      wxIconSvg = `<svg class="sv-wx-ico" viewBox="0 0 20 20" width="16" height="16" aria-hidden="true"><path d="M4.5,12 C2.8,12 1.8,10.8 1.8,9.4 C1.8,8 2.8,6.9 4.2,6.7 C4.8,4.8 6.7,3.5 8.9,3.5 C11.4,3.5 13.5,5.2 14,7.5 C15.7,7.7 17,9 17,10.6 C17,12.1 15.8,13 14.2,13 L4.5,13 Z" fill="#94a3b8"/><line x1="7.8" y1="14.5" x2="6.8" y2="17.6" stroke="#0284c7" stroke-width="1.4" stroke-linecap="round"/><line x1="12.2" y1="14.5" x2="11.2" y2="17.6" stroke="#0284c7" stroke-width="1.4" stroke-linecap="round"/></svg>`;
      const band1 = buildRainBand(120, 166, 30, groundY - 10, 12, 5, 0.25, 0.65);
      const band2 = buildRainBand(198, 228, 30, groundY - 24, 9, 2, 0.18, 0.48);
      weatherSvg = `
        <g pointer-events="none">
          ${band1}
          ${band2}
          <path d="M 116,23 C 116,17.5 120.5,13.5 126.5,13.5 C 129.5,9.5 136.5,8.5 142,11.5 C 147,9 154,11 156.5,16 C 161,16 164.5,19.5 164.5,23.5 C 164.5,27 161.5,30 157,30 L 122,30 C 118,30 116,27 116,23 Z" fill="#94a3b8"/>
          <path d="M 193,25 C 193,21 196.5,18 201,18 C 203.5,15 209,15 212.5,17 C 216,16 221,18 222.5,21.5 C 226,21.5 228.5,24 228.5,26.5 C 228.5,29 226,31 222.5,31 L 197.5,31 C 194.5,31 193,28.5 193,25 Z" fill="#cbd5e1"/>
        </g>`;
    } else {
      wxLabel = 'Light Rain';
      skyTop = '#e0f2fe'; skyBot = '#f8fafc';
      wxIconSvg = `<svg class="sv-wx-ico" viewBox="0 0 20 20" width="16" height="16" aria-hidden="true"><path d="M4.5,12 C2.8,12 1.8,10.8 1.8,9.4 C1.8,8 2.8,6.9 4.2,6.7 C4.8,4.8 6.7,3.5 8.9,3.5 C11.4,3.5 13.5,5.2 14,7.5 C15.7,7.7 17,9 17,10.6 C17,12.1 15.8,13 14.2,13 L4.5,13 Z" fill="#cbd5e1"/><line x1="9.8" y1="14.5" x2="9.0" y2="17.4" stroke="#38bdf8" stroke-width="1.4" stroke-linecap="round"/></svg>`;
      const band1 = buildRainBand(126, 166, 30, groundY - 22, 9, 3, 0.18, 0.55);
      weatherSvg = `
        <g pointer-events="none">
          ${band1}
          <path d="M 122,24 C 122,19 126,15 131.5,15 C 134.5,11 140.5,10.5 145,13.5 C 149.5,11.5 155.5,13.5 157.5,18 C 161.5,18 164.5,21 164.5,24.5 C 164.5,28 161.5,30 157.5,30 L 127.5,30 C 124,30 122,27.5 122,24 Z" fill="#cbd5e1"/>
          <path d="M 194,25.5 C 194,21.5 197,18.5 201.5,18.5 C 204,15.5 209,15.5 212,17.5 C 216,16.5 220,18.5 221.5,21.5 C 224.5,21.5 226.5,23.5 226.5,26.5 C 226.5,29 224.5,31 221.5,31 L 198,31 C 195.5,31 194,28.5 194,25.5 Z" fill="#e2e8f0"/>
        </g>`;
    }
  } else {
    wxLabel = 'Clear';
    skyTop = '#fef9c3'; skyBot = '#f8fafc';
    wxIconSvg = `<svg class="sv-wx-ico" viewBox="0 0 20 20" width="16" height="16" aria-hidden="true"><circle cx="10" cy="10" r="4.2" fill="#fbbf24"/><g stroke="#f59e0b" stroke-width="1.3" stroke-linecap="round"><line x1="10" y1="2.4" x2="10" y2="4.2"/><line x1="10" y1="15.8" x2="10" y2="17.6"/><line x1="2.4" y1="10" x2="4.2" y2="10"/><line x1="15.8" y1="10" x2="17.6" y2="10"/><line x1="4.6" y1="4.6" x2="5.9" y2="5.9"/><line x1="14.1" y1="14.1" x2="15.4" y2="15.4"/><line x1="15.4" y1="4.6" x2="14.1" y2="5.9"/><line x1="5.9" y1="14.1" x2="4.6" y2="15.4"/></g></svg>`;
    const sx = 224, sy = 25;
    const rays = [0, 45, 90, 135, 180, 225, 270, 315].map((deg) => {
      const rad = (deg * Math.PI) / 180;
      return `<line x1="${(sx + Math.cos(rad) * 10.5).toFixed(1)}" y1="${(sy + Math.sin(rad) * 10.5).toFixed(1)}" x2="${(sx + Math.cos(rad) * 14.5).toFixed(1)}" y2="${(sy + Math.sin(rad) * 14.5).toFixed(1)}" stroke="#f59e0b" stroke-width="1.3" stroke-linecap="round" opacity="0.8"/>`;
    }).join('');
    weatherSvg = `<g><circle cx="${sx}" cy="${sy}" r="8" fill="#fbbf24" opacity="0.92"/>${rays}</g>`;
  }

  const yWater = yOf(dNow);
  const yPeak = yOf(dPeak);
  const yFloor = yOf(ffeM);
  const yUnsafeDrive = yOf(0.30);

  // Right-side architectural ruler
  const stepM = maxM <= 3.0 ? 0.5 : 1.0;
  const tickVals = [];
  for (let v = 0; v <= maxM + 1e-4; v += stepM) tickVals.push(v);
  const ticks = tickVals.map((val) => {
    const ty = yOf(val);
    const major = Math.abs(val - Math.round(val)) < 1e-3;
    return `
      <line x1="274" y1="${ty.toFixed(1)}" x2="${major ? 282 : 279}" y2="${ty.toFixed(1)}" stroke="#94a3b8" stroke-width="${major ? 1.15 : 0.85}"/>
      ${major || val === 0.5 ? `<text x="285" y="${(ty + 3.0).toFixed(1)}" fill="#64748b" font-size="8.5" font-weight="${major ? 600 : 500}">${val.toFixed(1)}m</text>` : ''}
    `;
  }).join('');

  // Professional architectural 1-story house facade (door = 2.05 m, window sill = 0.95 m, eave = ffeM + 2.45 m)
  const houseSvg = !isRoad ? (() => {
    const hx = 18, hw = 80;
    const eaveY = Math.max(18, yOf(ffeM + 2.45));
    const ridgeY = Math.max(6, eaveY - 15);
    const doorTop = Math.max(eaveY + 6, yOf(ffeM + 2.02));
    const doorH = Math.max(12, yFloor - doorTop);
    const winBot = yOf(ffeM + 0.95);
    const winTop = Math.max(eaveY + 8, yOf(ffeM + 1.85));
    const winH = Math.max(10, winBot - winTop);
    return `
      <g>
        ${ffeM > 0.02 ? `<rect x="${hx}" y="${yFloor.toFixed(1)}" width="${hw}" height="${(groundY - yFloor).toFixed(1)}" fill="#cbd5e1" stroke="#64748b" stroke-width="0.9"/>` : ''}
        <rect x="${hx}" y="${eaveY.toFixed(1)}" width="${hw}" height="${(yFloor - eaveY).toFixed(1)}" fill="#ffffff" stroke="#94a3b8" stroke-width="1"/>
        <rect x="${hx}" y="${eaveY.toFixed(1)}" width="${hw}" height="4" fill="#cbd5e1" opacity="0.55"/>
        <polygon points="${hx - 6},${(eaveY + 2).toFixed(1)} ${hx + hw * 0.5},${ridgeY.toFixed(1)} ${hx + hw + 6},${(eaveY + 2).toFixed(1)}" fill="#334155"/>
        <polygon points="${hx - 3},${(eaveY + 1).toFixed(1)} ${hx + hw * 0.5},${(ridgeY + 2.5).toFixed(1)} ${hx + hw + 3},${(eaveY + 1).toFixed(1)}" fill="#475569"/>
        <rect x="${hx + 10}" y="${winTop.toFixed(1)}" width="25" height="${winH.toFixed(1)}" rx="1.5" fill="#e0f2fe" stroke="#64748b" stroke-width="0.95"/>
        <polygon points="${hx + 11},${(winTop + winH - 1).toFixed(1)} ${hx + 22},${(winTop + 1).toFixed(1)} ${hx + 27},${(winTop + 1).toFixed(1)} ${hx + 16},${(winTop + winH - 1).toFixed(1)}" fill="#ffffff" opacity="0.55"/>
        <line x1="${hx + 22.5}" y1="${winTop.toFixed(1)}" x2="${hx + 22.5}" y2="${(winTop + winH).toFixed(1)}" stroke="#64748b" stroke-width="0.85"/>
        <line x1="${hx + 10}" y1="${(winTop + winH * 0.5).toFixed(1)}" x2="${hx + 35}" y2="${(winTop + winH * 0.5).toFixed(1)}" stroke="#64748b" stroke-width="0.85"/>
        <rect x="${hx + 46}" y="${doorTop.toFixed(1)}" width="22" height="${doorH.toFixed(1)}" rx="1.5" fill="#64748b" stroke="#475569" stroke-width="0.95"/>
        <rect x="${hx + 49}" y="${(doorTop + 3).toFixed(1)}" width="16" height="${Math.max(4, doorH * 0.35).toFixed(1)}" rx="1" fill="#94a3b8" opacity="0.55"/>
        <circle cx="${hx + 63}" cy="${(doorTop + doorH * 0.55).toFixed(1)}" r="1.4" fill="#f8fafc"/>
        <line x1="${hx - 2}" y1="${yFloor.toFixed(1)}" x2="${hx + hw + 2}" y2="${yFloor.toFixed(1)}" stroke="#1e293b" stroke-width="2.1"/>
        <text x="${hx + hw * 0.5}" y="${groundY + 18}" text-anchor="middle" fill="#475569" font-size="8.5" font-weight="600">Building</text>
      </g>
    `;
  })() : '';

  // Sleek modern sedan vector (1.45 m tall)
  const carH = 1.45 * pxPerM;
  const carW = carH * 2.15;
  const carX = isRoad ? 54 : 114;
  const carY0 = groundY - carH;
  const sX = carW / 100;
  const sY = carH / 46;
  const carSvg = `
    <g>
      <g transform="translate(${carX.toFixed(1)}, ${carY0.toFixed(1)}) scale(${sX.toFixed(3)}, ${sY.toFixed(3)})">
        <path d="M 5,36 C 3,36 2,34 2,31 L 3,24 C 4,20 9,18 20,17 L 34,6 C 39,2.5 46,2 56,2 L 68,2 C 76,2 82,6 88,16 L 96,19 C 98.5,20 99,23 99,27 L 99,33 C 99,35 97,36 94,36 L 86,36 A 10,10 0 0 0 66,36 L 34,36 A 10,10 0 0 0 14,36 Z" fill="#334155" stroke="#1e293b" stroke-width="1.2"/>
        <path d="M 10,24 L 93,24" stroke="#94a3b8" stroke-width="0.9" opacity="0.45"/>
        <path d="M 35,8 C 39,5 45,4.5 54,4.5 L 65,4.5 C 72,4.5 77,7.5 82,15.5 L 26,15.5 Z" fill="#e0f2fe" opacity="0.92"/>
        <line x1="55" y1="4.5" x2="53" y2="15.5" stroke="#334155" stroke-width="1.7"/>
        <rect x="94" y="21" width="4.5" height="3.2" rx="1" fill="#fef08a"/>
        <rect x="2.5" y="21.5" width="3.8" height="3" rx="0.8" fill="#f87171"/>
        <circle cx="24" cy="36" r="9.5" fill="#0f172a"/>
        <circle cx="24" cy="36" r="4.6" fill="#cbd5e1"/>
        <circle cx="76" cy="36" r="9.5" fill="#0f172a"/>
        <circle cx="76" cy="36" r="4.6" fill="#cbd5e1"/>
      </g>
      <text x="${(carX + carW * 0.5).toFixed(1)}" y="${groundY + 18}" text-anchor="middle" fill="#475569" font-size="8.5" font-weight="600">Vehicle</text>
    </g>
  `;

  // Architectural solid human silhouette (1.70 m tall)
  const personH = 1.70 * pxPerM;
  const pScale = personH / 100;
  const px = isRoad ? 210 : 240;
  const pTopY = groundY - personH;
  const personSvg = `
    <g>
      <g transform="translate(${(px - 18 * pScale).toFixed(1)}, ${pTopY.toFixed(1)}) scale(${pScale.toFixed(3)})" fill="#334155">
        <circle cx="18" cy="10" r="8.2"/>
        <path d="M 10,21 C 5,21 2.5,25 2.5,31 L 2.5,53 C 2.5,55.5 4.2,57 6.2,57 C 8.2,57 9.5,55.5 9.5,53 L 9.5,33 L 11,33 L 11,96 C 11,98.5 12.8,100 14.8,100 C 16.8,100 17.5,98.5 17.5,96 L 17.5,62 L 18.5,62 L 18.5,96 C 18.5,98.5 19.2,100 21.2,100 C 23.2,100 25,98.5 25,96 L 25,33 L 26.5,33 L 26.5,53 C 26.5,55.5 27.8,57 29.8,57 C 31.8,57 33.5,55.5 33.5,53 L 33.5,31 C 33.5,25 31,21 26,21 Z"/>
      </g>
      <text x="${px}" y="${groundY + 18}" text-anchor="middle" fill="#475569" font-size="8.5" font-weight="600">Person</text>
    </g>
  `;

  const groundBar = isRoad
    ? `<rect x="10" y="${groundY}" width="260" height="8" rx="2" fill="#334155"/><line x1="20" y1="${groundY + 4}" x2="260" y2="${groundY + 4}" stroke="#f8fafc" stroke-width="1.3" stroke-dasharray="10,8"/>`
    : `<rect x="10" y="${groundY}" width="260" height="7" rx="2" fill="#cbd5e1" stroke="#94a3b8" stroke-width="0.8"/>`;

  const buildFloodParticles = (yTopW, yBotW, strokeCol, dotCol, opScale = 1.0) => {
    const hW = Math.max(0, yBotW - yTopW);
    if (hW < 4) return '';
    const rows = Math.max(1, Math.min(4, Math.floor(hW / 14) + 1));
    let out = '';
    for (let r = 0; r < rows; r++) {
      const py = yTopW + ((r + 0.5) / rows) * (hW - 2) + 1;
      const nSeg = 3 + (r % 2);
      for (let k = 0; k < nSeg; k++) {
        const px0 = 20 + ((r * 47 + k * 68) % 210);
        const segLen = 12 + ((r * 13 + k * 7) % 14);
        out += `<line x1="${px0}" y1="${py.toFixed(1)}" x2="${Math.min(264, px0 + segLen)}" y2="${py.toFixed(1)}" stroke="${strokeCol}" stroke-width="1.15" stroke-linecap="round" opacity="${(0.55 * opScale).toFixed(2)}"/>`;
        if (k % 2 === 0 && hW >= 10) {
          const dx = Math.min(262, px0 + segLen + 5);
          out += `<circle cx="${dx}" cy="${(py + 0.5).toFixed(1)}" r="1.05" fill="${dotCol}" opacity="${(0.45 * opScale).toFixed(2)}"/>`;
        }
      }
    }
    return out;
  };

  const waterSvg = isWet
    ? `
      <rect x="10" y="${yWater.toFixed(1)}" width="260" height="${(groundY - yWater).toFixed(1)}" fill="url(#svLandWater)"/>
      ${buildFloodParticles(yWater + 2, groundY - 1, '#ffffff', stColor, 0.95)}
      <line x1="10" y1="${(yWater + 1.5).toFixed(1)}" x2="270" y2="${(yWater + 1.5).toFixed(1)}" stroke="#ffffff" stroke-width="1" opacity="0.65"/>
      <line x1="10" y1="${yWater.toFixed(1)}" x2="270" y2="${yWater.toFixed(1)}" stroke="${stColor}" stroke-width="2.2"/>
    `
    : '';

  const showPeakLine = !envelopeMode && dPeak > Math.max(dNow, cut) + 0.05;
  const peakWashSvg = (showPeakLine && !isWet)
    ? `<rect x="10" y="${yPeak.toFixed(1)}" width="260" height="${(groundY - yPeak).toFixed(1)}" fill="rgba(239,68,68,0.13)"/>
       ${buildFloodParticles(yPeak + 2, groundY - 1, '#ef4444', '#dc2626', 0.55)}`
    : '';
  const peakPillW = 72;
  const peakPillX = isWet ? 18 : 132;
  const peakPillY = Math.max(topY + 2, Math.min(groundY - 19, yPeak - 18));
  const peakLineSvg = showPeakLine
    ? `${peakWashSvg}
       <line x1="10" y1="${yPeak.toFixed(1)}" x2="270" y2="${yPeak.toFixed(1)}" stroke="#dc2626" stroke-width="1.7" stroke-dasharray="4.5,3" opacity="0.92"/>
       <rect x="${peakPillX}" y="${peakPillY.toFixed(1)}" width="${peakPillW}" height="15" rx="7.5" fill="#ffffff" stroke="#dc2626" stroke-width="1.1"/>
       <text x="${(peakPillX + peakPillW * 0.5).toFixed(1)}" y="${(peakPillY + 10.6).toFixed(1)}" text-anchor="middle" fill="#dc2626" font-size="8.4" font-weight="700">Peak ${fmtDepth(dPeak, 2)}</text>`
    : '';

  const unsafeLineSvg = (isRoad && isWet)
    ? `<line x1="10" y1="${yUnsafeDrive.toFixed(1)}" x2="270" y2="${yUnsafeDrive.toFixed(1)}" stroke="#dc2626" stroke-width="1" stroke-dasharray="3,2.5" opacity="0.8"/>
       <line x1="14" y1="14" x2="28" y2="14" stroke="#dc2626" stroke-width="1.2" stroke-dasharray="3,2"/>
       <text x="32" y="17" fill="#dc2626" font-size="8.2" font-weight="600">0.3 m Unsafe to drive</text>`
    : '';

  // Only show water-depth pill when actually flooded (never show a confusing "Dry" tag)
  const pillW = 74;
  const pillX = isRoad ? 148 : 132;
  const pillY = Math.max(topY + 2, Math.min(groundY - 22, yWater - 22));
  const depthPillSvg = isWet
    ? `<rect x="${pillX}" y="${pillY.toFixed(1)}" width="${pillW}" height="17" rx="8.5" fill="${stColor}"/>
       <text x="${(pillX + pillW * 0.5).toFixed(1)}" y="${(pillY + 11.8).toFixed(1)}" text-anchor="middle" fill="#ffffff" font-size="9.2" font-weight="700">${fmtDepth(dNow, 2)}</text>`
    : '';

  const rainCol = rMm >= 25 ? '#dc2626' : (rMm >= 10 ? '#ea580c' : (rMm >= 5 ? '#d97706' : (rMm >= 2 ? '#0284c7' : (rMm >= 0.2 ? '#0369a1' : '#64748b'))));
  const cardHeading = isRoad ? title : (isWet ? 'Flood Impact' : wxLabel);
  const headRight = isWet
    ? (isRoad ? `${fmtDepth(dNow, 2)} on road` : `${fmtDepth(dNow, 2)}${ffeM > 0 ? ` · ${fmtDepth(aboveFloorM, 2)} above floor` : ''}`)
    : (rMm >= 0.2 ? `${obsRain !== null ? 'Obs ' : ''}${fmtRain(rMm, 1)}` : 'Dry');
  const headRightColor = isWet ? stColor : rainCol;

  const footParts = [];
  if (s1Sat !== null) footParts.push(`Soil ${Math.round(s1Sat * 100)}%${s1ApiMm !== null ? ` (API ${Math.round(s1ApiMm)} mm)` : ''}`);
  if (!envelopeMode && dPeak > Math.max(dNow, cut) + 0.03) footParts.push(`5d Peak ${fmtDepth(dPeak, 2)}`);
  const footHtml = footParts.length ? `<div class="sv-xs-foot"><span class="sv-xs-meta">${footParts.join(' · ')}</span></div>` : '';

  // 7-level graduated flood trend indicator (-3..+3) on right margin
  const tr = (!envelopeMode && Number.isFinite(trendRateMHr)) ? trendRateMHr : 0;
  const absTr = Math.abs(tr);
  let trendSvg = '';
  if ((isWet || dPeak >= cut) && absTr >= 0.002) {
    const rising = tr > 0;
    const tier = absTr >= 0.08 ? 3 : (absTr >= 0.02 ? 2 : 1);
    const dur = tier === 3 ? '0.8s' : (tier === 2 ? '1.3s' : '2.0s');
    const tCol = rising
      ? (tier === 3 ? '#dc2626' : (tier === 2 ? '#ea580c' : '#d97706'))
      : (tier === 3 ? '#2563eb' : (tier === 2 ? '#0891b2' : '#0d9488'));
    const trailOps = tier === 3 ? [0.35, 0.65, 1.0] : (tier === 2 ? [0.50, 1.0] : [1.0]);
    const cx = 319;
    const baseCy = 66;
    const stepY = 8.5;
    for (let i = 0; i < tier; i++) {
      const cy = baseCy + (i - (tier - 1) * 0.5) * stepY;
      // Leading tip (top for rising, bottom for falling) gets highest opacity (1.0)
      const orderIdx = rising ? (tier - 1 - i) : i;
      const baseOp = trailOps[orderIdx];
      const delay = (orderIdx * 0.18).toFixed(2);
      const pts = rising
        ? `${cx - 5.2},${(cy + 3.2).toFixed(1)} ${cx},${(cy - 3.2).toFixed(1)} ${cx + 5.2},${(cy + 3.2).toFixed(1)}`
        : `${cx - 5.2},${(cy - 3.2).toFixed(1)} ${cx},${(cy + 3.2).toFixed(1)} ${cx + 5.2},${(cy - 3.2).toFixed(1)}`;
      trendSvg += `<polyline class="sv-trend-chev" points="${pts}" fill="none" stroke="${tCol}" stroke-opacity="${baseOp}" stroke-width="2.2" stroke-linecap="round" stroke-linejoin="round" style="--sv-tdur:${dur};animation-delay:${delay}s"/>`;
    }
  } else if (isWet && !envelopeMode) {
    trendSvg = `
      <line x1="313.8" y1="63.5" x2="324.2" y2="63.5" stroke="#94a3b8" stroke-width="2.1" stroke-linecap="round"/>
      <line x1="313.8" y1="68.5" x2="324.2" y2="68.5" stroke="#94a3b8" stroke-width="2.1" stroke-linecap="round"/>
    `;
  }

  return `
    <div class="sv-xs-head">
      <span class="sv-xs-title">${!isWet && !isRoad ? wxIconSvg : ''}${_escShelter(cardHeading)}</span>
      <span class="sv-xs-status" style="color:${headRightColor}">${headRight}</span>
    </div>
    <svg class="sv-xs-svg" viewBox="0 0 ${W} ${H}" role="img" aria-label="${_escShelter(cardHeading)}">
      <defs>
        <linearGradient id="svSkyGrad" x1="0" y1="0" x2="0" y2="1">
          <stop offset="0%" stop-color="${skyTop}"/>
          <stop offset="100%" stop-color="${skyBot}"/>
        </linearGradient>
        <linearGradient id="svRainColGrad" x1="0" y1="0" x2="0" y2="1">
          <stop offset="0%" stop-color="#64748b" stop-opacity="0.72"/>
          <stop offset="65%" stop-color="#94a3b8" stop-opacity="0.24"/>
          <stop offset="100%" stop-color="#cbd5e1" stop-opacity="0"/>
        </linearGradient>
        <linearGradient id="svLandWater" x1="0" y1="0" x2="0" y2="1">
          <stop offset="0%" stop-color="${wTop}"/>
          <stop offset="100%" stop-color="${wBot}"/>
        </linearGradient>
      </defs>
      <rect x="0" y="0" width="${W}" height="${groundY}" fill="url(#svSkyGrad)"/>
      ${weatherSvg}
      ${houseSvg}
      ${carSvg}
      ${personSvg}
      ${rainOverlaySvg}
      ${waterSvg}
      ${peakLineSvg}
      ${unsafeLineSvg}
      ${groundBar}
      <line x1="278" y1="${topY}" x2="278" y2="${groundY}" stroke="#94a3b8" stroke-width="1.15"/>
      ${ticks}
      ${trendSvg}
      ${depthPillSvg}
    </svg>
    ${footHtml}
  `;
}

function getOrFetchRiverCrossSection(lon, lat, riverName = '') {
  if (!overlayState.riverXsCache) overlayState.riverXsCache = new Map();
  const key = `${lat.toFixed(4)},${lon.toFixed(4)}`;
  if (overlayState.riverXsCache.has(key)) {
    return overlayState.riverXsCache.get(key);
  }
  overlayState.riverXsCache.set(key, null);
  const qs = `lat=${encodeURIComponent(lat.toFixed(5))}&lon=${encodeURIComponent(lon.toFixed(5))}&river=${encodeURIComponent(riverName || '')}`;
  fetch(apiUrl(`api/v1/live/cross-section?${qs}`))
    .then((r) => (r.ok ? r.json() : null))
    .then((data) => {
      overlayState.riverXsCache.set(key, data && data.found ? data : { found: false });
      if (state.verdictTarget && Math.abs(state.verdictTarget.lat - lat) < 1e-4 && Math.abs(state.verdictTarget.lon - lon) < 1e-4) {
        renderSiteVerdict(true);
      }
    })
    .catch(() => {});
  return null;
}

function getOrFetchWaterbody(lon, lat) {
  if (!overlayState.waterbodyCache) overlayState.waterbodyCache = new Map();
  const key = `${lat.toFixed(4)},${lon.toFixed(4)}`;
  if (overlayState.waterbodyCache.has(key)) {
    return overlayState.waterbodyCache.get(key);
  }
  overlayState.waterbodyCache.set(key, null);
  const qs = `lat=${encodeURIComponent(lat.toFixed(5))}&lon=${encodeURIComponent(lon.toFixed(5))}`;
  fetch(apiUrl(`api/v1/live/waterbody?${qs}`))
    .then((r) => (r.ok ? r.json() : null))
    .then((data) => {
      overlayState.waterbodyCache.set(key, data && data.found ? data : { found: false });
      if (state.verdictTarget && Math.abs(state.verdictTarget.lat - lat) < 1e-4 && Math.abs(state.verdictTarget.lon - lon) < 1e-4) {
        renderSiteVerdict(true);
      }
    })
    .catch(() => {});
  return null;
}

function getOrFetchWeatherPoint(lon, lat) {
  if (!overlayState.weatherPointCache) overlayState.weatherPointCache = new Map();
  const runKey = wxAnim?.meta?.run_utc || '';
  const key = `${lat.toFixed(3)},${lon.toFixed(3)}|${runKey}`;
  if (overlayState.weatherPointCache.has(key)) {
    return overlayState.weatherPointCache.get(key);
  }
  if (overlayState.weatherPointCache.size >= 32) {
    const oldest = overlayState.weatherPointCache.keys().next().value;
    if (oldest !== undefined) overlayState.weatherPointCache.delete(oldest);
  }
  overlayState.weatherPointCache.set(key, null);
  const qs = `lat=${encodeURIComponent(lat.toFixed(5))}&lon=${encodeURIComponent(lon.toFixed(5))}`;
  fetch(apiUrl(`api/v1/weather/point?${qs}`))
    .then((r) => (r.ok ? r.json() : null))
    .then((data) => {
      overlayState.weatherPointCache.set(key, data && Array.isArray(data.steps) ? data : { steps: [] });
      if (state.verdictTarget && Math.abs(state.verdictTarget.lat - lat) < 1e-3 && Math.abs(state.verdictTarget.lon - lon) < 1e-3) {
        renderSiteVerdict(true);
      }
    })
    .catch(() => {
      overlayState.weatherPointCache.set(key, { steps: [] });
    });
  return null;
}

function jumpTimelineToEpochMs(targetEpochMs) {
  if (!Number.isFinite(targetEpochMs)) return;
  if (state.profile !== 'researcher' && state.spanHours > 0) {
    const rawBaseMs = state.startEpochMs
      || (state.serverContext?.context?.cycle_iso ? Date.parse(state.serverContext.context.cycle_iso) : Date.now());
    const baseSnap15Ms = Math.floor(rawBaseMs / 900_000) * 900_000;
    const minFrameHr = state.frames.length ? Math.round((state.frames[0]?.time_s || 0) / 3600) : 0;
    const hr = Math.round((targetEpochMs - baseSnap15Ms) / 3600_000);
    state.forecastHour = Math.max(minFrameHr, Math.min(state.spanHours, hr));
    state.frameIdx = findNearestFrameIdxByHour(state.frames, state.forecastHour);
    if ($('scrubber')) $('scrubber').value = String(state.frameIdx);
    updateTimeReadout();
    renderFloodCanvas(true);
    if (state.verdictTarget) renderSiteVerdict(true);
  }
}

function buildRainOutlook24hHtml(lon, lat, frameEpochMs, currentRainMmHr) {
  const pt = getOrFetchWeatherPoint(lon, lat);
  if (pt === null) {
    return `<div class="sv-rain-outlook"><div class="sv-ro-head"><span class="sv-ro-title">Rain accumulation</span><span class="sv-ro-loading">Loading…</span></div></div>`;
  }
  const steps = Array.isArray(pt.steps) ? pt.steps : [];
  const runMs = pt.run_utc ? Date.parse(pt.run_utc) : NaN;
  if (!steps.length || !Number.isFinite(runMs)) return '';

  const stepMap = new Map();
  for (const s of steps) {
    const sh = Number(s.step_h);
    const mmHr = Number.isFinite(Number(s.rain_mm_hr))
      ? Number(s.rain_mm_hr)
      : (Number.isFinite(Number(s.rain_3h_mm)) ? Number(s.rain_3h_mm) / 3.0 : 0);
    if (Number.isFinite(sh)) stepMap.set(sh, Math.max(0, mmHr));
  }
  const stepKeys = Array.from(stepMap.keys()).sort((a, b) => a - b);
  const sampleGlobal = (hr) => {
    if (stepMap.has(hr)) return stepMap.get(hr);
    if (!stepKeys.length || hr < stepKeys[0] || hr > stepKeys[stepKeys.length - 1]) return 0;
    let lo = stepKeys[0], hi = stepKeys[stepKeys.length - 1];
    for (let i = 0; i < stepKeys.length - 1; i++) {
      if (stepKeys[i] <= hr && stepKeys[i + 1] >= hr) {
        lo = stepKeys[i];
        hi = stepKeys[i + 1];
        break;
      }
    }
    const a = hi > lo ? (hr - lo) / (hi - lo) : 0;
    return stepMap.get(lo) * (1 - a) + stepMap.get(hi) * a;
  };

  // Optional 5.5 km regional radar/nowcast hourly samples (-12h..+3h around issued_utc)
  const reg = pt.regional && Array.isArray(pt.regional.steps) ? pt.regional : null;
  const regIssMs = reg && reg.issued_utc ? Date.parse(reg.issued_utc) : NaN;
  const regPts = [];
  if (reg && Number.isFinite(regIssMs)) {
    for (const rs of reg.steps) {
      const sm = Number(rs.step_min);
      const rm = Number(rs.rain_mm_hr);
      if (Number.isFinite(sm) && Number.isFinite(rm)) {
        regPts.push({ ms: regIssMs + sm * 60_000, sm, mm: Math.max(0, rm) });
      }
    }
    regPts.sort((a, b) => a.ms - b.ms);
  }
  const sampleAtEpoch = (epochMs) => {
    if (typeof sampleObservedRainAt === 'function' && epochMs <= getClockNowMs() + 1800_000) {
      const obs = sampleObservedRainAt(lon, lat, epochMs);
      if (obs !== null && Number.isFinite(obs)) return Math.max(0, obs);
    }
    const leadH = Math.round((epochMs - runMs) / 3600_000);
    const hasGlobal = stepKeys.length && leadH >= stepKeys[0] && leadH <= stepKeys[stepKeys.length - 1];
    const gMm = hasGlobal ? sampleGlobal(leadH) : null;
    if (regPts.length) {
      const minMs = regPts[0].ms - 1800_000;
      const maxMs = regPts[regPts.length - 1].ms + 1800_000;
      if (epochMs >= minMs && epochMs <= maxMs) {
        let best = regPts[0];
        let bestD = Math.abs(regPts[0].ms - epochMs);
        for (let i = 1; i < regPts.length; i++) {
          const d = Math.abs(regPts[i].ms - epochMs);
          if (d < bestD) { bestD = d; best = regPts[i]; }
        }
        if (bestD <= 3600_000) {
          // Full regional weight for past/now (<= 0m), smooth blend to global across actual regional horizon
          const maxRegMin = Math.max(180, regPts[regPts.length - 1].sm || 180);
          const wReg = best.sm <= 0 ? 1.0 : Math.max(0, Math.min(1, 1 - best.sm / maxRegMin));
          return best.mm * wReg + (gMm !== null ? gMm : 0) * (1 - wReg);
        }
      }
    }
    return gMm !== null ? gMm : 0;
  };

  // Centered 25-hour window: -12h .. 0h (active frame) .. +12h
  const t0Ms = Math.floor(frameEpochMs / 3600_000) * 3600_000;
  const bars = [];
  for (let off = -12; off <= 12; off++) {
    const epochMs = t0Ms + off * 3600_000;
    const mm = sampleAtEpoch(epochMs);
    bars.push({ idx: off + 12, off, epochMs, mm });
  }

  // Rolling totals anchored at active frame: 3h (0..+2h), 6h (0..+5h), 24h (-12h..+11h)
  const sum3 = bars.slice(12, 15).reduce((acc, b) => acc + b.mm, 0);
  const sum6 = bars.slice(12, 18).reduce((acc, b) => acc + b.mm, 0);
  const sum24 = bars.slice(0, 24).reduce((acc, b) => acc + b.mm, 0);
  const fmtAcc = (v) => (v >= 10 ? `${Math.round(v)} mm` : `${v.toFixed(1)} mm`);
  const accColor = (v, hi, mid) => (v >= hi ? '#dc2626' : (v >= mid ? '#d97706' : (v >= 0.5 ? '#0284c7' : '#64748b')));

  const peakMm = Math.max(...bars.map((b) => b.mm), 0);
  const maxScale = Math.max(8, peakMm * 1.22);
  const W = 320, H = 64;
  const padL = 6, padR = 6, topY = 14, baseY = 48;
  const chartW = W - padL - padR;
  const chartH = baseY - topY;
  const nBars = bars.length; // 25 (-12..+12)
  const slotW = chartW / nBars;
  const barW = Math.max(4, slotW - 2.4);

  const barColor = (mm) => {
    if (mm >= 25) return '#dc2626';
    if (mm >= 10) return '#ea580c';
    if (mm >= 5) return '#f59e0b';
    if (mm >= 2) return '#0284c7';
    if (mm >= 0.2) return '#38bdf8';
    return 'rgba(148,163,184,0.28)';
  };

  const tz = typeof getActiveTimeZone === 'function' ? getActiveTimeZone() : 'UTC';
  const fmtHrShort = (ms) => {
    try {
      const h24 = Number(new Date(ms).toLocaleString('en-GB', { hour: '2-digit', hour12: false, timeZone: tz }));
      if (!Number.isFinite(h24)) return '';
      const h12 = h24 % 12 || 12;
      return `${h12}${h24 >= 12 ? 'P' : 'A'}`;
    } catch (_) {
      return '';
    }
  };
  const fmtHrTooltip = (ms, off) => {
    const rel = off === 0 ? 'Selected' : (off > 0 ? `+${off}h` : `${off}h`);
    try {
      const t = new Date(ms).toLocaleTimeString('en-GB', { hour: '2-digit', minute: '2-digit', timeZone: tz });
      return `${t} (${rel})`;
    } catch (_) {
      return rel;
    }
  };

  // Up to 3 non-overlapping peak labels (>= 1.0 mm/hr)
  const labelIdx = new Set();
  if (peakMm >= 1.0) {
    const sorted = bars.filter((b) => b.mm >= 1.0).sort((a, b) => b.mm - a.mm);
    for (const cand of sorted) {
      if (labelIdx.size >= 3) break;
      let tooClose = false;
      for (const ex of labelIdx) {
        if (Math.abs(ex - cand.idx) < 4) { tooClose = true; break; }
      }
      if (!tooClose) labelIdx.add(cand.idx);
    }
  }

  const midX = padL + 12 * slotW + slotW * 0.5;
  let barsSvg = '';
  let labelsSvg = '';
  let ticksSvg = '';
  for (const b of bars) {
    const x = padL + b.idx * slotW + (slotW - barW) * 0.5;
    const h = b.mm >= 0.15 ? Math.max(2.5, (b.mm / maxScale) * chartH) : 1.5;
    const y = baseY - h;
    const col = barColor(b.mm);
    const pastOp = b.off < 0 ? ' opacity="0.62"' : '';
    const activeStroke = b.off === 0 ? ' stroke="#0f172a" stroke-width="1.1"' : '';
    const tip = `${fmtHrTooltip(b.epochMs, b.off)}: ${b.mm.toFixed(1)} mm/hr`;
    barsSvg += `<rect class="sv-ro-bar" data-epoch-ms="${b.epochMs}" x="${x.toFixed(1)}" y="${y.toFixed(1)}" width="${barW.toFixed(1)}" height="${h.toFixed(1)}" rx="1.6" fill="${col}"${pastOp}${activeStroke}><title>${tip}</title></rect>`;
    if (labelIdx.has(b.idx)) {
      const cx = x + barW * 0.5;
      const ly = Math.max(9.5, y - 3);
      labelsSvg += `<text x="${cx.toFixed(1)}" y="${ly.toFixed(1)}" text-anchor="middle" font-size="8.5" font-weight="600" fill="#1e293b">${b.mm >= 10 ? b.mm.toFixed(0) : b.mm.toFixed(1)}</text>`;
    }
    if (b.off === -12 || b.off === -6 || b.off === 0 || b.off === 6 || b.off === 12) {
      const cx = x + barW * 0.5;
      const anchor = b.off === -12 ? 'start' : (b.off === 12 ? 'end' : 'middle');
      const tx = b.off === -12 ? padL : (b.off === 12 ? W - padR : cx);
      const lbl = b.off === 0 ? fmtHrShort(b.epochMs) : (b.off === -12 ? '-12h' : (b.off === 12 ? '+12h' : fmtHrShort(b.epochMs)));
      const fw = b.off === 0 ? ' font-weight="700" fill="#0f172a"' : ' fill="#64748b"';
      ticksSvg += `<text x="${tx.toFixed(1)}" y="${H - 3}" text-anchor="${anchor}" font-size="8.5"${fw}>${lbl}</text>`;
    }
  }

  return `<div class="sv-rain-outlook">
    <div class="sv-ro-head">
      <span class="sv-ro-title">Rain accumulation</span>
      <span class="sv-ro-metrics">
        <span class="sv-ro-metric"><b style="color:${accColor(sum3, 30, 10)}">${fmtAcc(sum3)}</b><span>3h</span></span>
        <span class="sv-ro-metric"><b style="color:${accColor(sum6, 50, 20)}">${fmtAcc(sum6)}</b><span>6h</span></span>
        <span class="sv-ro-metric"><b style="color:${accColor(sum24, 100, 40)}">${fmtAcc(sum24)}</b><span>24h</span></span>
      </span>
    </div>
    <svg class="sv-ro-svg" viewBox="0 0 ${W} ${H}" width="${W}" height="${H}" role="img" aria-label="Rainfall histogram from -12h to +12h">
      <rect x="${padL}" y="${topY - 2}" width="${(midX - padL).toFixed(1)}" height="${(baseY - topY + 2).toFixed(1)}" fill="rgba(148,163,184,0.07)"/>
      <line x1="${midX.toFixed(1)}" y1="${topY - 4}" x2="${midX.toFixed(1)}" y2="${baseY + 2}" stroke="#ef4444" stroke-width="1.2" stroke-dasharray="2.5 2" opacity="0.85"/>
      <line x1="${padL}" y1="${baseY}" x2="${W - padR}" y2="${baseY}" stroke="rgba(148,163,184,0.35)" stroke-width="1"/>
      ${barsSvg}
      ${labelsSvg}
      ${ticksSvg}
    </svg>
  </div>`;
}

function buildWaterbodyCrossSectionSvg({ name, kind, areaHa, areaKm2, perimeterM, wseM, depthM, rainMmHr, obsRain }) {
  const kindLabels = {
    lake: 'Lake',
    reservoir: 'Reservoir',
    retention_pond: 'Retention Pond',
    pond: 'Pond',
    lagoon: 'Lagoon',
    oxbow: 'Oxbow Lake',
    mining_lake: 'Mining Lake',
    waterbody: 'Waterbody',
  };
  const kindLabel = kindLabels[kind] || 'Waterbody';
  const title = name ? `${name} · ${kindLabel}` : kindLabel;
  const areaStr = areaKm2 !== null && areaKm2 >= 1.0
    ? `${areaKm2.toFixed(2)} km²`
    : (areaHa !== null ? `${areaHa.toFixed(areaHa >= 10 ? 1 : 2)} ha` : '—');
  const perimStr = perimeterM !== null
    ? (perimeterM >= 1000 ? `${(perimeterM / 1000).toFixed(2)} km` : `${Math.round(perimeterM)} m`)
    : null;
  const rainTxt = `${obsRain !== null ? 'Obs ' : ''}Rain ${fmtRain(Number(rainMmHr) || 0, 1)}`;
  const depthPill = depthM !== null
    ? `Depth ${depthM.toFixed(1)} m`
    : (wseM !== null ? `Surface ${wseM.toFixed(1)} m MSL` : 'Permanent Water');
  const W = 332, H = 128;
  const bankY = 50, waterY = 56, bedY = 104;
  return `
    <div class="sv-xs-head">
      <span class="sv-xs-title">${_escShelter(title)}</span>
      <span class="sv-xs-status" style="color:#0d9488">Permanent ${kindLabel}</span>
    </div>
    <svg class="sv-xs-svg" viewBox="0 0 ${W} ${H}" role="img" aria-label="${_escShelter(title)}">
      <defs>
        <linearGradient id="svWbSky" x1="0" y1="0" x2="0" y2="1">
          <stop offset="0%" stop-color="#e0f2fe"/>
          <stop offset="100%" stop-color="#f8fafc"/>
        </linearGradient>
        <linearGradient id="svWbWater" x1="0" y1="0" x2="0" y2="1">
          <stop offset="0%" stop-color="#38bdf8" stop-opacity="0.72"/>
          <stop offset="100%" stop-color="#0369a1" stop-opacity="0.88"/>
        </linearGradient>
      </defs>
      <rect x="0" y="0" width="${W}" height="${H}" fill="url(#svWbSky)"/>
      <polygon points="0,${bankY} 44,${bankY} 88,${bedY} 244,${bedY} 288,${bankY} ${W},${bankY} ${W},${H} 0,${H}" fill="#e2e8f0" stroke="#94a3b8" stroke-width="1"/>
      <line x1="0" y1="${bankY}" x2="44" y2="${bankY}" stroke="#16a34a" stroke-width="2.2"/>
      <line x1="288" y1="${bankY}" x2="${W}" y2="${bankY}" stroke="#16a34a" stroke-width="2.2"/>
      <polygon points="49,${waterY} 283,${waterY} 244,${bedY} 88,${bedY}" fill="url(#svWbWater)"/>
      <line x1="49" y1="${waterY}" x2="283" y2="${waterY}" stroke="#0284c7" stroke-width="1.8"/>
      <line x1="88" y1="${waterY + 12}" x2="148" y2="${waterY + 12}" stroke="#bae6fd" stroke-width="1" opacity="0.65"/>
      <line x1="186" y1="${waterY + 18}" x2="242" y2="${waterY + 18}" stroke="#bae6fd" stroke-width="1" opacity="0.55"/>
      ${areaHa !== null ? `
        <line x1="56" y1="36" x2="276" y2="36" stroke="#0f766e" stroke-width="1" stroke-dasharray="3,2"/>
        <line x1="56" y1="32" x2="56" y2="40" stroke="#0f766e" stroke-width="1.2"/>
        <line x1="276" y1="32" x2="276" y2="40" stroke="#0f766e" stroke-width="1.2"/>
        <rect x="128" y="25" width="76" height="16" rx="8" fill="#ffffff" stroke="#0f766e" stroke-width="1"/>
        <text x="166" y="36" text-anchor="middle" fill="#0f766e" font-size="9.2" font-weight="700">${areaStr}</text>
      ` : ''}
      <rect x="108" y="72" width="116" height="17" rx="8.5" fill="#0c4a6e" opacity="0.88"/>
      <text x="166" y="83.6" text-anchor="middle" fill="#ffffff" font-size="9" font-weight="700">${_escShelter(depthPill)}</text>
      <text x="166" y="119" text-anchor="middle" fill="#64748b" font-size="8.2" font-weight="600">Basin Floor${depthM === null ? ' (bathymetry unmeasured)' : ''}</text>
    </svg>
    <div class="sv-xs-foot">
      <span class="sv-xs-meta">${areaHa !== null ? `Area ${areaStr}` : 'Permanent Water'}${perimStr ? ` · Perimeter ${perimStr}` : ''} · ${rainTxt}</span>
    </div>
  `;
}

async function ensureRiverChannelsLayer() {
  if (!map || !map.isStyleLoaded()) return;
  const visible = Boolean(overlayState.showRiverChannels);
  const z = map.getZoom();
  if (z < 10.5) {
    if (map.getLayer('arus-river-channels-fill')) {
      try {
        map.setPaintProperty('arus-river-channels-fill', 'fill-opacity', 0.0);
        map.setLayoutProperty('arus-river-channels-outline', 'visibility', 'none');
      } catch (_) {}
    }
    return;
  }
  const b = map.getBounds();
  const bboxKey = `${b.getWest().toFixed(2)},${b.getSouth().toFixed(2)},${b.getEast().toFixed(2)},${b.getNorth().toFixed(2)}`;
  if (overlayState.riverChannelsBboxKey !== bboxKey && !overlayState.riverChannelsLoading) {
    overlayState.riverChannelsLoading = true;
    try {
      const resp = await fetch(apiUrl(`api/v1/live/river-channels?bbox=${encodeURIComponent(bboxKey)}`));
      if (resp.ok) {
        overlayState.riverChannelsData = await resp.json();
        overlayState.riverChannelsBboxKey = bboxKey;
      }
    } catch (_) {}
    overlayState.riverChannelsLoading = false;
  }
  const fc = overlayState.riverChannelsData;
  if (!fc || !Array.isArray(fc.features)) return;
  if (!map.getSource('arus-river-channels')) {
    const beforeId = map.getLayer('arus-river-halo') ? 'arus-river-halo' : undefined;
    try {
      map.addSource('arus-river-channels', { type: 'geojson', data: fc });
      map.addLayer(
        {
          id: 'arus-river-channels-fill',
          type: 'fill',
          source: 'arus-river-channels',
          paint: {
            'fill-color': '#0284c7',
            'fill-opacity': visible ? 0.24 : 0.0,
          },
        },
        beforeId
      );
      map.addLayer(
        {
          id: 'arus-river-channels-outline',
          type: 'line',
          source: 'arus-river-channels',
          layout: { visibility: visible ? 'visible' : 'none' },
          paint: {
            'line-color': '#0369a1',
            'line-width': 1.25,
            'line-dasharray': [3, 2],
            'line-opacity': 0.8,
          },
        },
        beforeId
      );
    } catch (_) {}
  } else {
    try {
      const src = map.getSource('arus-river-channels');
      if (src && typeof src.setData === 'function' && overlayState._riverChannelsUploadedKey !== overlayState.riverChannelsBboxKey) {
        src.setData(fc);
        overlayState._riverChannelsUploadedKey = overlayState.riverChannelsBboxKey;
      }
      map.setPaintProperty('arus-river-channels-fill', 'fill-opacity', visible ? 0.24 : 0.0);
      map.setLayoutProperty('arus-river-channels-outline', 'visibility', visible ? 'visible' : 'none');
    } catch (_) {}
  }
}

function buildRiverCrossSectionSvg({ wwName, nearGauge, riverXs = null, overbankM, rainMmHr, obsRain }) {
  const W = 324, H = 166;
  const bankLeft = 8, leftRimX = 34, leftToeX = 62, rightToeX = 164, rightRimX = 192, bankRight = 218;
  const midX = 0.5 * (leftToeX + rightToeX); // 113
  const topY = 26, bedY = 132;
  let curVal, normVal, alertVal, warnVal, dangerVal, unitSuffix, stLabel, stColor, waterTopCol, waterBotCol, headroomTxt, footLeft;

  if (nearGauge && Number.isFinite(nearGauge.level_m)) {
    const frameMs = typeof getCurrentFrameEpochMs === 'function' ? getCurrentFrameEpochMs() : Date.now();
    const rsf = overlayState.riverStageForecast;
    let fcstDeltaM = 0;
    let isFcstStage = false;
    if (rsf && rsf.issued_utc && Array.isArray(rsf.steps_h) && rsf.stations && nearGauge.station_id) {
      const ser = rsf.stations[String(nearGauge.station_id)];
      const issMs = Date.parse(rsf.issued_utc);
      if (Array.isArray(ser) && ser.length === rsf.steps_h.length && Number.isFinite(issMs)) {
        const leadH = (frameMs - issMs) / 3600_000;
        if (leadH > 1.0) {
          isFcstStage = true;
          const sh = rsf.steps_h;
          const clamped = Math.max(sh[0], Math.min(sh[sh.length - 1], leadH));
          let i0 = 0;
          for (let i = 0; i < sh.length - 1; i++) {
            if (sh[i] <= clamped) i0 = i;
          }
          const i1 = Math.min(sh.length - 1, i0 + 1);
          const a = sh[i1] > sh[i0] ? (clamped - sh[i0]) / (sh[i1] - sh[i0]) : 0;
          fcstDeltaM = ser[i0] * (1 - a) + ser[i1] * a;
        }
      }
    }
    curVal = nearGauge.level_m + fcstDeltaM;
    nearGauge._isFcstStage = isFcstStage;
    normVal = Number.isFinite(nearGauge.normal_m) ? nearGauge.normal_m : curVal - 1.5;
    alertVal = Number.isFinite(nearGauge.alert_m) ? nearGauge.alert_m : normVal + 2.0;
    warnVal = Number.isFinite(nearGauge.warning_m) ? nearGauge.warning_m : alertVal + 1.0;
    dangerVal = Number.isFinite(nearGauge.danger_m) ? nearGauge.danger_m : warnVal + 1.0;
    unitSuffix = ' m';
    if (curVal >= dangerVal) {
      stLabel = 'Danger'; stColor = '#dc2626'; waterTopCol = 'rgba(239,68,68,0.72)'; waterBotCol = 'rgba(185,28,28,0.88)';
    } else if (curVal >= warnVal) {
      stLabel = 'Warning'; stColor = '#ea580c'; waterTopCol = 'rgba(249,115,22,0.68)'; waterBotCol = 'rgba(194,65,12,0.86)';
    } else if (curVal >= alertVal) {
      stLabel = 'Alert'; stColor = '#ca8a04'; waterTopCol = 'rgba(234,179,8,0.62)'; waterBotCol = 'rgba(161,98,7,0.84)';
    } else {
      stLabel = 'Normal'; stColor = '#0284c7'; waterTopCol = 'rgba(56,189,248,0.62)'; waterBotCol = 'rgba(2,132,199,0.85)';
    }
    const toDanger = dangerVal - curVal;
    headroomTxt = toDanger > 0
      ? `${toDanger.toFixed(2)} m below Danger`
      : `+${Math.abs(toDanger).toFixed(2)} m above Danger`;
    const upd = nearGauge.updated_myt ? ` · ${nearGauge.updated_myt}` : '';
    footLeft = `${_escShelter(nearGauge.name)} (${nearGauge.distKm.toFixed(1)} km${upd})`;
  } else {
    const hasXsGeom = Boolean(
      riverXs && riverXs.found
      && Number.isFinite(riverXs.z_bed_m)
      && Number.isFinite(riverXs.z_wse_m)
      && Number.isFinite(riverXs.z_bank_left_m)
      && Number.isFinite(riverXs.z_bank_right_m)
    );
    const bf = hasXsGeom
      ? Math.max(1.2, Math.min(10.0, Math.min(riverXs.z_bank_left_m, riverXs.z_bank_right_m) - riverXs.z_bed_m))
      : 1.80;
    const baseDepth = hasXsGeom
      ? Math.max(0.35, Math.min(bf * 0.65, riverXs.z_wse_m - riverXs.z_bed_m))
      : 0.65;
    normVal = baseDepth;
    alertVal = normVal + (bf - normVal) * 0.50;
    warnVal = normVal + (bf - normVal) * 0.78;
    dangerVal = bf;
    const rainLift = Math.min((bf - normVal) * 0.45, Math.max(0, Number(rainMmHr) || 0) * 0.025);
    curVal = overbankM >= 0.05 ? bf + overbankM : Math.min(bf - 0.05, normVal + rainLift);
    unitSuffix = ' m';
    if (overbankM >= 0.05) {
      stLabel = 'Danger'; stColor = '#dc2626'; waterTopCol = 'rgba(239,68,68,0.72)'; waterBotCol = 'rgba(185,28,28,0.88)';
    } else if (curVal >= warnVal) {
      stLabel = 'Warning'; stColor = '#ea580c'; waterTopCol = 'rgba(249,115,22,0.68)'; waterBotCol = 'rgba(194,65,12,0.86)';
    } else if (curVal >= alertVal) {
      stLabel = 'Alert'; stColor = '#ca8a04'; waterTopCol = 'rgba(234,179,8,0.62)'; waterBotCol = 'rgba(161,98,7,0.84)';
    } else {
      stLabel = 'Normal'; stColor = '#0284c7'; waterTopCol = 'rgba(56,189,248,0.62)'; waterBotCol = 'rgba(2,132,199,0.85)';
    }
    headroomTxt = overbankM >= 0.05
      ? `+${overbankM.toFixed(2)} m overbank`
      : `${Math.max(0, bf - curVal).toFixed(2)} m below bankfull`;
    footLeft = `${_escShelter(wwName)} · Modelled cross-section (ungauged)`;
  }

  // Use only measured/extracted river cross-section widths (never invent widths from gauge headroom)
  const hasRealXs = Boolean(riverXs && riverXs.found && Number.isFinite(riverXs.top_width_m));
  const topWidthM = hasRealXs ? Math.round(riverXs.top_width_m) : null;
  const botWidthM = hasRealXs && Number.isFinite(riverXs.bottom_width_m) ? Math.round(riverXs.bottom_width_m) : null;
  const widthPrefix = (hasRealXs && riverXs.width_source === 'measured_wc_osm') ? '' : '~';

  const span = Math.max(1.0, dangerVal - normVal);
  const bedVal = Math.min(normVal - span * 0.32, curVal - span * 0.14);
  const maxVal = Math.max(dangerVal + span * 0.18, curVal + span * 0.14);
  const yOf = (v) => {
    const t = Math.max(0, Math.min(1, (v - bedVal) / Math.max(0.1, maxVal - bedVal)));
    return bedY - t * (bedY - topY);
  };

  const yNorm = yOf(normVal);
  const yAlert = yOf(alertVal);
  const yWarn = yOf(warnVal);
  const yDanger = yOf(dangerVal);
  const yCur = yOf(curVal);
  const crestY = Math.max(topY + 4, Math.min(bedY - 26, yDanger));

  const xAtY = (y) => {
    if (y <= crestY) return [bankLeft, bankRight];
    const f = Math.max(0, Math.min(1, (y - crestY) / Math.max(1, bedY - crestY)));
    return [
      leftRimX + f * (leftToeX - leftRimX),
      rightRimX - f * (rightRimX - rightToeX),
    ];
  };
  const [wlX, wrX] = xAtY(yCur);
  const waterPoly = yCur <= crestY
    ? `${bankLeft},${yCur.toFixed(1)} ${bankRight},${yCur.toFixed(1)} ${bankRight},${crestY.toFixed(1)} ${rightRimX},${crestY.toFixed(1)} ${rightToeX},${bedY} ${leftToeX},${bedY} ${leftRimX},${crestY.toFixed(1)} ${bankLeft},${crestY.toFixed(1)}`
    : `${wlX.toFixed(1)},${yCur.toFixed(1)} ${wrX.toFixed(1)},${yCur.toFixed(1)} ${rightToeX},${bedY} ${leftToeX},${bedY}`;

  const bankPoly = `${bankLeft},${crestY.toFixed(1)} ${leftRimX},${crestY.toFixed(1)} ${leftToeX},${bedY} ${rightToeX},${bedY} ${rightRimX},${crestY.toFixed(1)} ${bankRight},${crestY.toFixed(1)} ${bankRight},${H - 22} ${bankLeft},${H - 22}`;

  // De-overlap right-side threshold labels (minimum 12 px vertical separation) while keeping lines at exact elevation
  const thrs = [
    { y: yDanger, ly: yDanger, col: '#dc2626', lbl: 'Danger', val: dangerVal },
    { y: yWarn, ly: yWarn, col: '#ea580c', lbl: 'Warning', val: warnVal },
    { y: yAlert, ly: yAlert, col: '#ca8a04', lbl: 'Alert', val: alertVal },
    { y: yNorm, ly: yNorm, col: '#16a34a', lbl: 'Normal', val: normVal },
  ].sort((a, b) => a.y - b.y);
  const minGap = 12.5;
  for (let i = 1; i < thrs.length; i++) {
    if (thrs[i].ly < thrs[i - 1].ly + minGap) {
      thrs[i].ly = thrs[i - 1].ly + minGap;
    }
  }
  const maxLblY = bedY + 2;
  if (thrs[thrs.length - 1].ly > maxLblY) {
    thrs[thrs.length - 1].ly = maxLblY;
    for (let i = thrs.length - 2; i >= 0; i--) {
      if (thrs[i].ly > thrs[i + 1].ly - minGap) {
        thrs[i].ly = thrs[i + 1].ly - minGap;
      }
    }
  }

  const thrSvg = thrs.map((t) => {
    const leader = Math.abs(t.ly - t.y) > 1.0
      ? `<line x1="${bankRight + 1}" y1="${t.y.toFixed(1)}" x2="${bankRight + 8}" y2="${t.ly.toFixed(1)}" stroke="${t.col}" stroke-width="0.9" opacity="0.75"/>`
      : '';
    return `
      <line x1="${leftRimX}" y1="${t.y.toFixed(1)}" x2="${bankRight + 1}" y2="${t.y.toFixed(1)}" stroke="${t.col}" stroke-width="1" stroke-dasharray="3,2.5" opacity="0.85"/>
      ${leader}
      <text x="${bankRight + 10}" y="${(t.ly + 3.2).toFixed(1)}" fill="${t.col}" font-size="9.2" font-weight="600">${t.lbl} ${t.val.toFixed(1)}m</text>
    `;
  }).join('');

  const curLabel = nearGauge ? `${curVal.toFixed(2)}${unitSuffix}` : (overbankM >= 0.05 ? `+${overbankM.toFixed(2)}m` : `${curVal.toFixed(2)} m`);
  const frameMs = typeof getCurrentFrameEpochMs === 'function' ? getCurrentFrameEpochMs() : Date.now();
  const isNearNow = Math.abs(frameMs - Date.now()) <= 90 * 60_000;
  const pillPrefix = nearGauge ? (nearGauge._isFcstStage ? 'FCST' : (isNearNow ? 'NOW' : 'LIVE')) : 'EST';
  const topDimY = Math.max(10, crestY - 11);
  const botDimY = bedY + 14;
  const pillW = 96;
  const rawPillY = Math.max(topY + 2, Math.min(bedY - 20, yCur - 19));
  // Avoid overlapping the Top width label when water is near/above bankfull
  const pillY = (hasRealXs && rawPillY < topDimY + 8)
    ? Math.min(bedY - 20, Math.max(topDimY + 9, yCur + 5))
    : rawPillY;
  const rainTxt = `${obsRain !== null ? 'Obs ' : ''}Rain ${fmtRain(rainMmHr, 1)}`;

  return `
    <div class="sv-xs-head">
      <span class="sv-xs-title">${_escShelter(wwName)} Cross-Section</span>
      <span class="sv-xs-status" style="color:${stColor}">${stLabel} · ${curLabel}</span>
    </div>
    <svg class="sv-xs-svg" viewBox="0 0 ${W} ${H}" role="img" aria-label="River cross-section showing current level ${curLabel}">
      <defs>
        <linearGradient id="svXsWater" x1="0" y1="0" x2="0" y2="1">
          <stop offset="0%" stop-color="${waterTopCol}"/>
          <stop offset="100%" stop-color="${waterBotCol}"/>
        </linearGradient>
      </defs>
      <polygon points="${waterPoly}" fill="url(#svXsWater)"/>
      <polygon points="${bankPoly}" fill="rgba(148,163,184,0.22)" stroke="rgba(100,116,139,0.55)" stroke-width="1.35"/>
      <line x1="${bankLeft}" y1="${crestY.toFixed(1)}" x2="${leftRimX}" y2="${crestY.toFixed(1)}" stroke="#16a34a" stroke-width="2.2" opacity="0.75"/>
      <line x1="${rightRimX}" y1="${crestY.toFixed(1)}" x2="${bankRight}" y2="${crestY.toFixed(1)}" stroke="#16a34a" stroke-width="2.2" opacity="0.75"/>
      ${hasRealXs ? `<g stroke="#64748b" stroke-width="0.9" fill="#475569" font-size="8.5" font-weight="600">
        <line x1="${leftRimX}" y1="${topDimY.toFixed(1)}" x2="${rightRimX}" y2="${topDimY.toFixed(1)}"/>
        <line x1="${leftRimX}" y1="${(topDimY - 3).toFixed(1)}" x2="${leftRimX}" y2="${(topDimY + 3).toFixed(1)}"/>
        <line x1="${rightRimX}" y1="${(topDimY - 3).toFixed(1)}" x2="${rightRimX}" y2="${(topDimY + 3).toFixed(1)}"/>
        <rect x="${(midX - 32).toFixed(1)}" y="${(topDimY - 6).toFixed(1)}" width="64" height="11" rx="3" fill="var(--hud-well, #f1f5f9)" stroke="none"/>
        <text x="${midX}" y="${(topDimY + 2.8).toFixed(1)}" text-anchor="middle" stroke="none">Top ${widthPrefix}${topWidthM} m</text>
        ${botWidthM !== null ? `<line x1="${leftToeX}" y1="${botDimY}" x2="${rightToeX}" y2="${botDimY}"/>
        <line x1="${leftToeX}" y1="${botDimY - 3}" x2="${leftToeX}" y2="${botDimY + 3}"/>
        <line x1="${rightToeX}" y1="${botDimY - 3}" x2="${rightToeX}" y2="${botDimY + 3}"/>
        <rect x="${(midX - 32).toFixed(1)}" y="${botDimY - 6}" width="64" height="11" rx="3" fill="var(--hud-well, #f1f5f9)" stroke="none"/>
        <text x="${midX}" y="${botDimY + 2.8}" text-anchor="middle" stroke="none">Bed ${widthPrefix}${botWidthM} m</text>` : ''}
      </g>` : `<text x="${midX}" y="${botDimY + 2}" text-anchor="middle" fill="#64748b" font-size="8.5">Riverbed</text>`}
      ${thrSvg}
      <line x1="${wlX.toFixed(1)}" y1="${yCur.toFixed(1)}" x2="${wrX.toFixed(1)}" y2="${yCur.toFixed(1)}" stroke="${stColor}" stroke-width="2.2"/>
      <rect x="${(midX - pillW / 2).toFixed(1)}" y="${pillY.toFixed(1)}" width="${pillW}" height="17" rx="8.5" fill="${stColor}"/>
      <text x="${midX}" y="${(pillY + 11.8).toFixed(1)}" text-anchor="middle" fill="#ffffff" font-size="9.2" font-weight="700">${pillPrefix} ${curLabel}</text>
    </svg>
    <div class="sv-xs-foot">
      <span class="sv-xs-gauge">${footLeft}</span>
      <span class="sv-xs-meta">${headroomTxt} · ${rainTxt}</span>
    </div>
  `;
}

function findNearestRiverGauge(lon, lat, maxKm = 8.0, riverName = '') {
  const liveList = Array.isArray(overlayState.waterLevels?.stations) ? overlayState.waterLevels.stations : [];
  const spots = liveList.length ? liveList : (Array.isArray(state.outlookHotspots) ? state.outlookHotspots : []);
  const normR = String(riverName || '').toLowerCase().replace(/^sungai\s+|^sg\.?\s+|^batang\s+|^btg\.?\s+/, '').trim();
  let best = null;
  let bestScore = Infinity;
  const cosL = Math.max(0.2, Math.cos((lat * Math.PI) / 180));
  for (const s of spots) {
    if (!Number.isFinite(s.lat) || !Number.isFinite(s.lon) || s.kind === 'tide') continue;
    const d = Math.hypot((s.lat - lat) * 111.32, (s.lon - lon) * 111.32 * cosL);
    if (d > maxKm) continue;
    const sRiverTxt = `${s.river || ''} ${s.name || ''}`.toLowerCase();
    const sameRiver = normR.length >= 3 && sRiverTxt.includes(normR);
    // Strict match: only bind a gauge on the same river (<= maxKm) or directly on-site (<= 1.5 km)
    if (!sameRiver && d > 1.5) continue;
    const score = sameRiver ? d * 0.25 : d;
    if (score < bestScore) {
      bestScore = score;
      best = { ...s, distKm: d, sameRiver };
    }
  }
  return best;
}

function classifyPinLocationContext(lon, lat) {
  // 0. Atlas-first exact corridor containment (works at any zoom; river beats adjacent roads)
  const atlasHit = queryAtlasCorridorLocal(lon, lat);
  if (atlasHit) {
    return {
      kind: 'river',
      featureName: atlasHit.riverName || '',
      reachId: atlasHit.reachId,
      riverId: atlasHit.riverId,
      widthM: atlasHit.widthM,
    };
  }
  if (!map) return { kind: 'land', featureName: '' };
  try {
    const pt = map.project([lon, lat]);
    const z = map.getZoom();
    // 1. Tight +/-5 px check right under the pin tip: river/Atlas corridor beats adjacent road
    const tightFeats = map.queryRenderedFeatures([[pt.x - 5, pt.y - 5], [pt.x + 5, pt.y + 5]]);
    let tightRoad = null;
    let tightDrain = null;
    for (const f of tightFeats) {
      const lid = String(f.layer?.id || '').toLowerCase();
      const sl = String(f.sourceLayer || '').toLowerCase();
      const cls = String(f.properties?.class || '').toLowerCase();
      const nm = String(f.properties?.name || f.properties?.name_en || '').trim();
      if (
        lid === 'arus-atlas-corridor-fill'
        || lid === 'arus-atlas-corridor-bank'
        || lid === 'arus-atlas-centerline'
      ) {
        return {
          kind: 'river',
          featureName: String(f.properties?.river_name || nm || '').trim(),
          reachId: f.properties?.reach_id ?? null,
          riverId: f.properties?.river_id ?? null,
          widthM: Number.isFinite(Number(f.properties?.width_m)) ? Number(f.properties.width_m) : null,
        };
      }
      if (lid === 'arus-river-line' || lid === 'arus-river-halo' || lid === 'arus-river-channels-fill') {
        return { kind: 'river', featureName: String(f.properties?.river || nm || '') };
      }
      if (sl === 'waterway') {
        if (cls === 'river' || cls === 'canal') {
          return { kind: 'river', featureName: nm };
        }
        if (!tightDrain) tightDrain = { kind: 'drain', featureName: nm };
      }
      if (sl === 'water' && (cls === 'river' || cls === 'canal')) {
        return { kind: 'river', featureName: nm };
      }
      if (z >= 13.0 && sl === 'transportation' && !tightRoad) {
        if (cls === 'motorway' || cls === 'trunk' || cls === 'primary' || cls === 'secondary' || cls === 'tertiary' || cls === 'minor' || cls === 'street') {
          tightRoad = { kind: 'road', featureName: nm };
        }
      }
    }
    if (tightRoad) return tightRoad;
    if (tightDrain) return tightDrain;

    // 2. Slightly wider check for major river channels, waterbodies, and coastal water
    const rad = z >= 12 ? 10 : (z >= 9.5 ? 7 : 4);
    const feats = map.queryRenderedFeatures([[pt.x - rad, pt.y - rad], [pt.x + rad, pt.y + rad]]);
    let waterbodyFallback = null;
    let coastalFallback = null;
    for (const f of feats) {
      const lid = String(f.layer?.id || '').toLowerCase();
      const sl = String(f.sourceLayer || '').toLowerCase();
      const cls = String(f.properties?.class || '').toLowerCase();
      const nm = String(f.properties?.name || f.properties?.name_en || '').trim();
      if (
        lid === 'arus-atlas-corridor-fill'
        || lid === 'arus-atlas-corridor-bank'
        || lid === 'arus-atlas-centerline'
      ) {
        return {
          kind: 'river',
          featureName: String(f.properties?.river_name || nm || '').trim(),
          reachId: f.properties?.reach_id ?? null,
          riverId: f.properties?.river_id ?? null,
          widthM: Number.isFinite(Number(f.properties?.width_m)) ? Number(f.properties.width_m) : null,
        };
      }
      if (lid === 'arus-river-line' || lid === 'arus-river-halo' || lid === 'arus-river-channels-fill') {
        return { kind: 'river', featureName: String(f.properties?.river || nm || '') };
      }
      if (sl === 'waterway' && (cls === 'river' || cls === 'canal')) {
        return { kind: 'river', featureName: nm };
      }
      if (sl === 'water') {
        if (cls === 'river' || cls === 'canal') {
          return { kind: 'river', featureName: nm };
        }
        if (cls === 'ocean' || cls === 'sea' || cls === 'bay' || cls === 'estuary' || cls === 'tidalflat') {
          if (!coastalFallback) coastalFallback = { kind: 'coastal', featureName: nm };
        } else {
          if (!waterbodyFallback) waterbodyFallback = { kind: 'waterbody', featureName: nm };
        }
      }
    }
    if (waterbodyFallback) return waterbodyFallback;
    if (coastalFallback) return coastalFallback;
  } catch (_) {}
  return { kind: 'land', featureName: '' };
}

function renderHydrographInspector() {
  if (!state.selectedCell || !state.grid || !state.frames.length) return;
  const meta = state.grid.metadata;
  const env = state.grid.envelope;
  const { col, row } = state.selectedCell;
  const idx = row * meta.cols + col;
  $('site-verdict')?.classList.add('hidden');
  $('inspector').classList.remove('hidden');
  $('inspector-svg').classList.remove('hidden');

  if (!meta.active_mask[idx]) {
    $('inspector-title').textContent = `Cell (${col}, ${row}) · Out of coverage`;
    $('inspector-svg').innerHTML = `<text x="170" y="66" text-anchor="middle" fill="#e11d48" font-family="Inter, sans-serif" font-size="11" font-weight="500">NODATA — never treated as dry</text>`;
    $('inspector-stats').innerHTML = '';
    return;
  }

  const times = state.frames.map((f) => f.time_s);
  const depths = state.frames.map((f) => f.depth[idx]);
  const tMax = Math.max(1, times[times.length - 1]);
  const dPeak = Math.max(env.max_depth_m[idx], ...depths);
  const yMax = Math.max(dPeak * 1.15, env.threshold_m * 1.3, 0.05);

  const pts = times.map((t, i) => {
    const x = 38 + (t / tMax) * 288;
    const y = 104 - (depths[i] / yMax) * 82;
    return `${x.toFixed(1)},${y.toFixed(1)}`;
  }).join(' ');
  const ty = 104 - (env.threshold_m / yMax) * 82;
  const curT = state.frames[Math.min(state.frameIdx, state.frames.length - 1)].time_s;
  const cx = 38 + (curT / tMax) * 288;

  const [minLon, minLat, maxLon, maxLat] = meta.wgs84_bounds;
  const hLon = minLon + ((col + 0.5) / meta.cols) * (maxLon - minLon);
  const hLat = minLat + ((row + 0.5) / meta.rows) * (maxLat - minLat);
  $('inspector-title').textContent = `Hydrograph · ${hLat.toFixed(4)}°, ${hLon.toFixed(4)}°`;
  const pinColors = ['#0d9488', '#d97706', '#7c3aed'];
  const pinLines = state.pinnedProbes
    .filter((p) => !(p.col === col && p.row === row))
    .map((p, k) => {
      const pidx = p.row * meta.cols + p.col;
      if (pidx < 0 || pidx >= meta.cols * meta.rows) return '';
      const ppts = times.map((t, i) => {
        const x = 38 + (t / tMax) * 288;
        const y = 104 - (Math.min(yMax, state.frames[i].depth[pidx]) / yMax) * 82;
        return `${x.toFixed(1)},${y.toFixed(1)}`;
      }).join(' ');
      return `<polyline points="${ppts}" fill="none" stroke="${pinColors[k % pinColors.length]}" stroke-width="1.5" stroke-dasharray="3 2"/>`;
    }).join('');
  $('inspector-svg').innerHTML = `
    <line x1="38" y1="22" x2="326" y2="22" stroke="rgba(100,116,139,0.22)"/>
    <line x1="38" y1="104" x2="326" y2="104" stroke="rgba(100,116,139,0.45)"/>
    <polygon points="${pts} 326,104 38,104" fill="rgba(2,132,199,0.18)"/>
    ${pinLines}
    <polyline points="${pts}" fill="none" stroke="#0284c7" stroke-width="2"/>
    <line x1="38" y1="${ty.toFixed(1)}" x2="326" y2="${ty.toFixed(1)}" stroke="#e11d48" stroke-dasharray="4 3" stroke-width="1.2"/>
    <line x1="${cx.toFixed(1)}" y1="18" x2="${cx.toFixed(1)}" y2="104" stroke="#d97706" stroke-width="1.2"/>
    <text x="34" y="25" text-anchor="end" fill="#64748b" font-family="JetBrains Mono, monospace" font-size="10">${yMax.toFixed(2)}</text>
    <text x="34" y="107" text-anchor="end" fill="#64748b" font-family="JetBrains Mono, monospace" font-size="10">0.00</text>
    <text x="324" y="${(ty - 4).toFixed(1)}" text-anchor="end" fill="#e11d48" font-family="Inter, sans-serif" font-size="10" font-weight="500">Threshold ${fmtDepth(env.threshold_m, 2)}</text>
  `;
  const totalSec = Math.max(1, times[times.length - 1] || 1);
  const onset = env.onset_time_s[idx] >= 0 ? fmtSimOffset(env.onset_time_s[idx], totalSec) : '—';
  const rec = computeRecessionSummary(idx, env.threshold_m || 0.15).label;
  $('inspector-stats').innerHTML = `
    <div class="mini-stat"><div class="mini-k">Peak Depth</div><div class="mini-v">${fmtDepth(dPeak, 2)}</div></div>
    <div class="mini-stat"><div class="mini-k">Max Speed</div><div class="mini-v">${fmtSpeed(env.max_speed_m_s[idx], 2)}</div></div>
    <div class="mini-stat"><div class="mini-k">Onset</div><div class="mini-v">${onset}</div></div>
    <div class="mini-stat"><div class="mini-k">Recession</div><div class="mini-v">${rec}</div></div>
  `;
}

function renderCrossSectionInspector() {
  if (state.xsecPts.length !== 2 || !state.grid || !state.frames.length) return;
  const meta = state.grid.metadata;
  const frame = state.frames[Math.min(state.frameIdx, state.frames.length - 1)];
  const [a, b] = state.xsecPts;
  const steps = 40;
  const beds = [];
  const wses = [];
  for (let i = 0; i <= steps; i++) {
    const t = i / steps;
    const c = Math.min(meta.cols - 1, Math.max(0, Math.round(a.col + (b.col - a.col) * t)));
    const r = Math.min(meta.rows - 1, Math.max(0, Math.round(a.row + (b.row - a.row) * t)));
    const idx = r * meta.cols + c;
    const z = meta.bed_m[idx];
    const h = meta.active_mask[idx] ? frame.depth[idx] : 0;
    beds.push(z);
    wses.push(z + h);
  }
  const zMin = Math.min(...beds) - 0.15;
  const zMax = Math.max(...wses) + 0.25;
  const span = Math.max(0.25, zMax - zMin);
  const bedPts = beds.map((z, i) => `${(38 + (i / steps) * 288).toFixed(1)},${(104 - ((z - zMin) / span) * 82).toFixed(1)}`).join(' ');
  const wsePts = wses.map((z, i) => `${(38 + (i / steps) * 288).toFixed(1)},${(104 - ((z - zMin) / span) * 82).toFixed(1)}`).join(' ');
  const bedRev = [...beds].reverse().map((z, i) => `${(38 + ((steps - i) / steps) * 288).toFixed(1)},${(104 - ((z - zMin) / span) * 82).toFixed(1)}`).join(' ');

  const lenM = Math.hypot((b.col - a.col) * meta.dx_m, (b.row - a.row) * meta.dy_m);
  const maxH = Math.max(...wses.map((w, i) => w - beds[i]));

  $('site-verdict')?.classList.add('hidden');
  $('inspector').classList.remove('hidden');
  $('inspector-svg').classList.remove('hidden');
  $('inspector-title').textContent = `Cross-Section A → B (${lenM.toFixed(0)} m)`;
  $('inspector-svg').innerHTML = `
    <polygon points="${wsePts} ${bedRev}" fill="rgba(2,132,199,0.42)"/>
    <polygon points="${bedPts} 326,104 38,104" fill="rgba(100,116,139,0.28)"/>
    <polyline points="${bedPts}" fill="none" stroke="#64748b" stroke-width="1.6"/>
    <polyline points="${wsePts}" fill="none" stroke="#0284c7" stroke-width="2"/>
    <text x="34" y="25" text-anchor="end" fill="#64748b" font-family="JetBrains Mono, monospace" font-size="10">${zMax.toFixed(1)}m</text>
    <text x="34" y="107" text-anchor="end" fill="#64748b" font-family="JetBrains Mono, monospace" font-size="10">${zMin.toFixed(1)}m</text>
    <text x="40" y="118" fill="#64748b" font-family="Inter, sans-serif" font-size="10" font-weight="500">A</text>
    <text x="324" y="118" text-anchor="end" fill="#64748b" font-family="Inter, sans-serif" font-size="10" font-weight="500">B (${lenM.toFixed(0)}m)</text>
  `;
  $('inspector-stats').innerHTML = `
    <div class="mini-stat"><div class="mini-k">Length</div><div class="mini-v">${lenM.toFixed(0)} m</div></div>
    <div class="mini-stat"><div class="mini-k">Max Depth</div><div class="mini-v">${maxH.toFixed(2)} m</div></div>
    <div class="mini-stat"><div class="mini-k">Bed Min</div><div class="mini-v">${Math.min(...beds).toFixed(2)} m</div></div>
    <div class="mini-stat"><div class="mini-k">WSE Max</div><div class="mini-v">${Math.max(...wses).toFixed(2)} m</div></div>
  `;
}

function lonLatToTilePixel(lon, lat, zoom) {
  const n = Math.pow(2, zoom);
  const x = ((lon + 180) / 360) * n;
  const latRad = (lat * Math.PI) / 180;
  const y = ((1 - Math.log(Math.tan(latRad) + 1 / Math.cos(latRad)) / Math.PI) / 2) * n;
  const tx = Math.floor(x);
  const ty = Math.floor(y);
  const px = Math.min(255, Math.max(0, Math.floor((x - tx) * 256)));
  const py = Math.min(255, Math.max(0, Math.floor((y - ty) * 256)));
  return { tx, ty, px, py };
}

function loadTerrariumTileOnce(z, tx, ty) {
  return new Promise((resolve) => {
    const img = new Image();
    img.crossOrigin = 'anonymous';
    const timer = setTimeout(() => resolve(null), 8000);
    img.onload = () => {
      clearTimeout(timer);
      const c = document.createElement('canvas');
      c.width = 256;
      c.height = 256;
      const ctx = c.getContext('2d');
      ctx.drawImage(img, 0, 0, 256, 256);
      resolve(ctx.getImageData(0, 0, 256, 256).data);
    };
    img.onerror = () => {
      clearTimeout(timer);
      resolve(null);
    };
    img.src = `https://s3.amazonaws.com/elevation-tiles-prod/terrarium/${z}/${tx}/${ty}.png`;
  });
}

async function loadTerrariumTile(z, tx, ty) {
  const first = await loadTerrariumTileOnce(z, tx, ty);
  if (first) return first;
  return loadTerrariumTileOnce(z, tx, ty);
}

// Gentle 1-pass 3x3 smoothing to remove single-pixel Terrarium quantization pits while keeping channels
function smoothScreeningDem(raw, cols, rows) {
  const out = new Array(raw.length);
  for (let r = 0; r < rows; r++) {
    for (let c = 0; c < cols; c++) {
      const idx = r * cols + c;
      const center = raw[idx];
      if (center === null) { out[idx] = null; continue; }
      let sum = 0;
      let cnt = 0;
      for (let dr = -1; dr <= 1; dr++) {
        for (let dc = -1; dc <= 1; dc++) {
          if (dr === 0 && dc === 0) continue;
          const nr = r + dr;
          const nc = c + dc;
          if (nr >= 0 && nr < rows && nc >= 0 && nc < cols) {
            const v = raw[nr * cols + nc];
            if (v !== null) { sum += v; cnt++; }
          }
        }
      }
      out[idx] = cnt > 0 ? center * 0.55 + (sum / cnt) * 0.45 : center;
    }
  }
  return out;
}

async function fetchTerrariumElevations(centerLon, centerLat, cols, rows, dxM) {
  const key = `${centerLon.toFixed(4)},${centerLat.toFixed(4)},${cols},${rows},${dxM}`;
  if (state.cachedDem && state.cachedDem.key === key) {
    return state.cachedDem.elevations;
  }
  const widthM = cols * dxM;
  const heightM = rows * dxM;
  const mPerDegLat = 111320.0;
  const mPerDegLon = Math.max(10000.0, 111320.0 * Math.cos((centerLat * Math.PI) / 180));
  const minLon = centerLon - (widthM * 0.5) / mPerDegLon;
  const maxLon = centerLon + (widthM * 0.5) / mPerDegLon;
  const minLat = centerLat - (heightM * 0.5) / mPerDegLat;
  const maxLat = centerLat + (heightM * 0.5) / mPerDegLat;

  const zoom = dxM >= 600 ? 10 : dxM >= 120 ? 12 : dxM >= 45 ? 13 : 14;
  const needed = new Map();
  const samples = [];
  for (let r = 0; r < rows; r++) {
    const lat = minLat + ((r + 0.5) / rows) * (maxLat - minLat);
    for (let c = 0; c < cols; c++) {
      const lon = minLon + ((c + 0.5) / cols) * (maxLon - minLon);
      const tp = lonLatToTilePixel(lon, lat, zoom);
      const tkey = `${tp.tx}/${tp.ty}`;
      if (!needed.has(tkey)) needed.set(tkey, { tx: tp.tx, ty: tp.ty });
      samples.push({ tkey, px: tp.px, py: tp.py });
    }
  }

  const tileData = new Map();
  await Promise.all(
    Array.from(needed.entries()).map(async ([tkey, { tx, ty }]) => {
      const data = await loadTerrariumTile(zoom, tx, ty);
      if (data) tileData.set(tkey, data);
    }),
  );
  if (tileData.size === 0) return null;

  const raw = [];
  let validCount = 0;
  let minZ = Infinity;
  let maxZ = -Infinity;
  const useSubgridPool = dxM >= 150;
  for (const s of samples) {
    const data = tileData.get(s.tkey);
    if (!data) { raw.push(null); continue; }
    // Keep open ocean / narrow sea straits (center z <= 0.05 m) strictly masked as nodata;
    // never let neighboring coastal land pixels promote a sea cell into active land.
    const cOff = (s.py * 256 + s.px) * 4;
    const centerZ = (data[cOff] * 256 + data[cOff + 1] + data[cOff + 2] / 256) - 32768;
    if (!(Number.isFinite(centerZ) && centerZ > 0.05)) {
      raw.push(null);
      continue;
    }
    let z = centerZ;
    if (useSubgridPool) {
      // 3x3 sub-grid lower-quartile (p25) pooling preserves narrow inland flood valleys
      // (e.g. 300-500 m kampung depressions) on coarse district/statewide meshes.
      const vals = [];
      for (let dy = -1; dy <= 1; dy++) {
        const py = Math.min(255, Math.max(0, s.py + dy));
        for (let dx = -1; dx <= 1; dx++) {
          const px = Math.min(255, Math.max(0, s.px + dx));
          const off = (py * 256 + px) * 4;
          const v = (data[off] * 256 + data[off + 1] + data[off + 2] / 256) - 32768;
          if (Number.isFinite(v) && v > 0.05) vals.push(v);
        }
      }
      if (vals.length >= 3) {
        vals.sort((a, b) => a - b);
        z = vals[Math.floor(vals.length * 0.25)];
      }
    }
    raw.push(z);
    validCount++;
    if (z < minZ) minZ = z;
    if (z > maxZ) maxZ = z;
  }
  if (validCount < cols * rows * 0.15 || (maxZ - minZ) < 0.2) return null;
  const elevations = smoothScreeningDem(raw, cols, rows);
  // Build a high-resolution shoreline land mask at rasterCanvas resolution from the
  // already-fetched Terrarium tiles so coarse coastal cells never bleed onto sea channels.
  const maskW = rasterCanvas.width;
  const maskH = rasterCanvas.height;
  const landMask = new Uint8Array(maskW * maskH);
  for (let py = 0; py < maskH; py++) {
    const lat = maxLat - ((py + 0.5) / maskH) * (maxLat - minLat);
    for (let px = 0; px < maskW; px++) {
      const lon = minLon + ((px + 0.5) / maskW) * (maxLon - minLon);
      const tp = lonLatToTilePixel(lon, lat, zoom);
      const d = tileData.get(`${tp.tx}/${tp.ty}`);
      if (!d) { landMask[py * maskW + px] = 1; continue; }
      const off = (tp.py * 256 + tp.px) * 4;
      const v = (d[off] * 256 + d[off + 1] + d[off + 2] / 256) - 32768;
      landMask[py * maskW + px] = (Number.isFinite(v) && v > 0.05) ? 1 : 0;
    }
  }
  state.cachedDem = { key, elevations, landMask, maskW, maskH };
  // One-shot land-clipped framing for coastal regional boundaries (removes empty sea wedge)
  if (state.boundaryNeedsLandFit && state.boundaryGeoJson && map && !state.fixedView) {
    state.boundaryNeedsLandFit = false;
    let lMinLon = Infinity, lMaxLon = -Infinity, lMinLat = Infinity, lMaxLat = -Infinity;
    for (let r = 0; r < rows; r++) {
      const lat = minLat + ((r + 0.5) / rows) * (maxLat - minLat);
      for (let c = 0; c < cols; c++) {
        if (elevations[r * cols + c] === null) continue;
        const lon = minLon + ((c + 0.5) / cols) * (maxLon - minLon);
        if (!pointInGeom(lon, lat, state.boundaryGeoJson)) continue;
        if (lon < lMinLon) lMinLon = lon;
        if (lon > lMaxLon) lMaxLon = lon;
        if (lat < lMinLat) lMinLat = lat;
        if (lat > lMaxLat) lMaxLat = lat;
      }
    }
    if (Number.isFinite(lMinLon) && lMaxLon > lMinLon && lMaxLat > lMinLat) {
      const vw = window.innerWidth || 1280;
      const vh = window.innerHeight || 800;
      map.stop();
      map.fitBounds([[lMinLon, lMinLat], [lMaxLon, lMaxLat]], {
        padding: {
          top: Math.min(64, Math.round(vh * 0.12)),
          bottom: Math.min(78, Math.round(vh * 0.14)),
          left: Math.min(310, Math.round(vw * 0.24)),
          right: Math.min(235, Math.round(vw * 0.20)),
        },
        pitch: 0,
        bearing: 0,
        duration: 0,
      });
    }
  }
  return elevations;
}

function normalizeStormStops(stops) {
  if (!Array.isArray(stops) || stops.length === 0) return [];
  const clean = [];
  for (const s of stops) {
    if (!s) continue;
    const start = Number(s.start_min);
    const end = Number(s.end_min);
    const rain = Number(s.rain_mm_hr);
    if (!Number.isFinite(start) || !Number.isFinite(end) || !Number.isFinite(rain)) continue;
    if (start < 0 || end <= start) continue;
    clean.push({
      start_min: Number(start.toFixed(2)),
      end_min: Number(end.toFixed(2)),
      rain_mm_hr: Math.min(1000, Math.max(0, Number(rain.toFixed(2)))),
    });
  }
  clean.sort((a, b) => a.start_min - b.start_min);
  const nonOverlapping = [];
  let cursor = 0;
  for (const s of clean) {
    const st = Math.max(s.start_min, cursor);
    if (s.end_min <= st) continue;
    nonOverlapping.push({ start_min: st, end_min: s.end_min, rain_mm_hr: s.rain_mm_hr });
    cursor = s.end_min;
  }
  return nonOverlapping.slice(0, 64);
}

function evaluateStormStopsAt(stops, minute) {
  if (!Array.isArray(stops) || stops.length === 0) return 0;
  const t = Math.max(0, Number(minute) || 0);
  for (const s of stops) {
    if (t >= s.start_min && t < s.end_min) return Math.max(0, Number(s.rain_mm_hr) || 0);
  }
  const last = stops[stops.length - 1];
  if (last && Math.abs(t - last.end_min) <= 1e-6) return Math.max(0, Number(last.rain_mm_hr) || 0);
  return 0;
}

function hasWebGpuSupport() {
  return typeof navigator !== 'undefined' && 'gpu' in navigator;
}

function resolveActiveFidelity(overrideBackend = null) {
  const sc = state.simConfig;
  const presetId = FIDELITY_PRESETS[sc.fidelityPreset] ? sc.fidelityPreset : 'balanced';
  const backend = overrideBackend || (
    sc.compute === 'auto' && state.wasmAvailable && hasWebGpuSupport() ? 'webgpu' : 'server'
  );
  const maxCells = studioCapabilities.maxCellsForBackend(backend);
  return resolveFidelityPreset(presetId, { maxCells, backend });
}

let executionPlanSeq = 0;
let executionPlanController = null;

async function fetchExecutionPlan(resolvedOverride = null) {
  const noteEl = $('sim-fidelity-note');
  if (!noteEl) return null;
  const sc = state.simConfig || {};
  const res = resolvedOverride || resolveActiveFidelity();
  const cols = state.boundaryGrid ? state.boundaryGrid.cols : res.cols;
  const rows = state.boundaryGrid ? state.boundaryGrid.rows : res.rows;
  const dxM = state.boundaryGrid ? state.boundaryGrid.dxM : 30.0;
  const domainWidthM = Math.max(10.0, cols * dxM);
  const domainHeightM = Math.max(10.0, rows * dxM);
  const horizonHoursMap = { '6h': 6, '1d': 24, '2d': 48, '3d': 72, '5d': 120 };
  const forecastHorizonH = horizonHoursMap[sc.horizon] || Math.max(0.25, (Number(sc.durationS) || 360) / 3600);
  const payload = {
    domain_width_m: domainWidthM,
    domain_height_m: domainHeightM,
    target_dx_m: dxM,
    forecast_horizon_h: forecastHorizonH,
    has_local_interventions: Array.isArray(state.interventions) && state.interventions.length > 0,
    has_drainage_network: Boolean(sc.enableDrain && (Number(sc.urbanDrainMmHr) > 0 || Number(sc.stormDrainScore) > 0)),
    has_prescribed_breach: false,
    has_webgpu: hasWebGpuSupport(),
  };

  const reqSeq = ++executionPlanSeq;
  if (executionPlanController) {
    try { executionPlanController.abort(); } catch (_) {}
  }
  const controller = typeof AbortController === 'function' ? new AbortController() : null;
  executionPlanController = controller;

  try {
    const resp = await fetch(apiUrl('api/v1/plan'), {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify(payload),
      signal: controller ? controller.signal : undefined,
    });
    if (!resp.ok || reqSeq !== executionPlanSeq) return null;
    const plan = await resp.json();
    if (reqSeq !== executionPlanSeq || !plan || typeof plan !== 'object') return null;
    state.lastExecutionPlan = plan;
    const warnings = Array.isArray(plan.warnings)
      ? plan.warnings.filter((w) => typeof w === 'string' && w.trim().length > 0)
      : [];
    const baseNote = noteEl.dataset.baseNote || res.note;
    if (warnings.length > 0) {
      noteEl.textContent = `${baseNote} · ${warnings.join(' · ')}`;
      noteEl.classList.add('clamped');
    } else {
      noteEl.textContent = baseNote;
    }
    return plan;
  } catch (_) {
    return null;
  }
}

function updateFidelityPresetNote(resolvedOverride = null) {
  const sel = $('sim-fidelity-preset');
  const noteEl = $('sim-fidelity-note');
  const presetId = FIDELITY_PRESETS[state.simConfig.fidelityPreset] ? state.simConfig.fidelityPreset : 'balanced';
  if (sel && sel.value !== presetId) sel.value = presetId;
  if (!noteEl) return;
  const res = resolvedOverride || resolveActiveFidelity();
  noteEl.dataset.baseNote = res.note;
  noteEl.textContent = res.note;
  noteEl.classList.toggle('clamped', Boolean(res.clamped));
  void fetchExecutionPlan(res);
}

const VALID_INITIAL_STATE_SOURCES = new Set([
  'dry',
  'user-specified',
  'operational-checkpoint',
  'historical-checkpoint',
  'reconstructed',
]);

function normalizeDrainageSchedule(list) {
  if (!Array.isArray(list) || list.length === 0) return [];
  const out = [];
  for (const item of list) {
    const timeS = Number(item?.time_s);
    const drainMmHr = Number(item?.drain_mm_hr);
    if (Number.isFinite(timeS) && timeS >= 0 && Number.isFinite(drainMmHr) && drainMmHr >= 0 && drainMmHr <= 500) {
      out.push({ time_s: timeS, drain_mm_hr: drainMmHr });
    }
  }
  return out;
}

function normalizeWindSchedule(list) {
  if (!Array.isArray(list) || list.length === 0) return [];
  const out = [];
  for (const item of list) {
    const timeS = Number(item?.time_s);
    const speedMS = Number(item?.speed_m_s);
    const dirDeg = Number(item?.direction_deg);
    const surgeM = item?.surge_m === undefined ? 0 : Number(item.surge_m);
    if (
      Number.isFinite(timeS) && timeS >= 0
      && Number.isFinite(speedMS) && speedMS >= 0 && speedMS <= 120
      && Number.isFinite(dirDeg)
      && Number.isFinite(surgeM) && surgeM >= -5 && surgeM <= 15
    ) {
      out.push({ time_s: timeS, speed_m_s: speedMS, direction_deg: dirDeg, surge_m: surgeM });
    }
  }
  return out;
}

function resolveInitialStateSource(sc) {
  if (typeof sc?.initialStateSource === 'string' && VALID_INITIAL_STATE_SOURCES.has(sc.initialStateSource)) {
    return sc.initialStateSource;
  }
  return 'dry';
}

async function buildRequestPayload(opts = {}) {
  const sc = state.simConfig;
  const landChoice = sc.soil === 'green-ampt'
    ? { kind: 'modified-green-ampt', suction_m: 0.11, conductivity_m_per_s: 0.000015, maximum_deficit: 0.35 }
    : { kind: 'impervious' };
  const boundary = sc.boundary === 'closed'
    ? { kind: 'closed' }
    : { kind: 'transmissive' };
  const resolvedFidelity = resolveActiveFidelity(opts.targetBackend || null);
  updateFidelityPresetNote(resolvedFidelity);
  const cols = state.boundaryGrid ? state.boundaryGrid.cols : resolvedFidelity.cols;
  const rows = state.boundaryGrid ? state.boundaryGrid.rows : resolvedFidelity.rows;
  const dxM = state.boundaryGrid ? state.boundaryGrid.dxM : 30.0;
  const sampled = state.uploadedDem
    ? null
    : await fetchTerrariumElevations(state.center.lon, state.center.lat, cols, rows, dxM);

  const mult = Number.isFinite(sc.rainMult) && sc.rainMult > 0 ? sc.rainMult : 1.0;
  const horizonHoursMap = { '6h': 6, '1d': 24, '2d': 48, '3d': 72, '5d': 120 };
  const targetHours = horizonHoursMap[sc.horizon] || 48;
  let hourlyRain = (state.hourlyRainMm || []).slice(0, targetHours).map((v) => v * mult);
  let spatialGrid = state.spatialRainGrid ? {
    ...state.spatialRainGrid,
    hourly_mm: (state.spatialRainGrid.hourly_mm || []).map((row) => row.slice(0, targetHours).map((v) => v * mult)),
    et0_mm: (state.spatialRainGrid.et0_mm || []).map((row) => row.slice(0, targetHours)),
  } : null;
  if (spatialGrid && spatialGrid.hourly_mm?.[0]?.length) {
    state.spanHours = spatialGrid.hourly_mm[0].length;
  }
  let durationS = sc.durationS;

  if (sc.mode === 'stress') {
    const days = Math.max(1, Math.min(5, Math.round(sc.stressDays || 3)));
    const nHours = days * 24;
    const mmHr = Math.max(0.5, (sc.stressMmDay || 150) / 24.0);
    hourlyRain = Array.from({ length: nHours }, (_, h) => {
      const phase = Math.sin((h / Math.max(1, nHours - 1)) * Math.PI);
      return Number((mmHr * (0.4 + 1.2 * phase)).toFixed(2));
    });
    spatialGrid = null;
    state.spanHours = nHours;
    durationS = Math.min(3600, Math.max(360, Math.round((nHours * 3600) / 200)));
  } else if (sc.mode === 'physics') {
    const nHours = Math.max(2, targetHours);
    const rainHr = Math.min(1000, Math.max(0, (sc.rainfallMmHr || 0) * mult));
    const stormHours = Math.max(1, Math.min(nHours, Math.round((sc.durationS || 3600) >= 1800 ? (sc.durationS / 3600) : 1)));
    hourlyRain = Array.from({ length: nHours }, (_, h) => (h < stormHours ? Number(rainHr.toFixed(2)) : 0));
    spatialGrid = null;
    state.spanHours = nHours;
    durationS = Math.min(360, Math.max(120, Math.ceil((nHours * 3600) / 180)));
  }

  const validStormStops = normalizeStormStops(sc.stormStops);
  if (validStormStops.length > 0 && sc.mode !== 'stress') {
    const totalMin = Math.max(1, ...validStormStops.map((s) => s.end_min));
    hourlyRain = [];
    spatialGrid = null;
    state.spanHours = totalMin / 60.0;
    durationS = Math.min(3600, Math.max(120, Math.ceil((totalMin * 60) / 220)));
    state.activeStormStops = validStormStops.map((s) => ({ ...s }));
    state.activeSimHourlyRainMm = [];
  } else {
    state.activeStormStops = null;
    state.activeSimHourlyRainMm = Array.isArray(hourlyRain) ? hourlyRain.slice() : [];
  }

  const nRainHours = Math.max(
    hourlyRain.length,
    spatialGrid?.hourly_mm?.[0]?.length || 0,
  );
  if (nRainHours > 0) {
    // Keep time compression <= 220x (safely under backend 240x CFL/compression guard)
    const minDurForHours = Math.ceil((nRainHours * 3600) / 220);
    durationS = Math.max(durationS, minDurForHours);
  }

  const evapDay = sc.enableEvap ? (state.evapMmDay > 0 ? state.evapMmDay : 4.5) : 0;
  const drainHr = sc.enableDrain ? (state.drainageMmHr > 0 ? state.drainageMmHr : 3.0) : 0;

  return {
    center_lon: state.center.lon,
    center_lat: state.center.lat,
    cols,
    rows,
    dx_m: dxM,
    rainfall_mm_per_hr: Math.min(1000, Math.max(0, sc.rainfallMmHr * mult)),
    hyetograph: sc.hyetograph,
    duration_s: durationS,
    manning_n: sc.manningN,
    land: landChoice,
    boundary,
    threshold_m: 0.12,
    precision: 'f64',
    interventions: state.interventions.length > 0 ? state.interventions : (sc.startDry ? [] : (state.liveInterventions || [])),
    baseline_interventions: state.baselineInterventions,
    ascii_dem: state.uploadedDem,
    terrain_elevations_m: sampled,
    terrain_provenance: sampled ? 'BrowserTerrariumScreening' : null,
    initial_state_source: resolveInitialStateSource(sc),
    drainage_schedule: normalizeDrainageSchedule(sc.drainageSchedule),
    wind_schedule: normalizeWindSchedule(sc.windSchedule),
    antecedent_rain_mm: sc.startDry ? 0 : (state.antecedentMm || 0),
    hourly_rain_mm: hourlyRain,
    storm_stops: validStormStops.length > 0 && sc.mode !== 'stress' ? validStormStops : null,
    spatial_rain_grid: spatialGrid,
    hourly_tide_m: sc.tideMode === 'off' ? [] : (state.hourlyTideM || []),
    drainage_mm_per_hr: drainHr,
    storm_drain_score: Number.isFinite(sc.stormDrainScore) ? Math.min(1, Math.max(0, sc.stormDrainScore)) : 0.5,
    storm_drain_grid: Array.isArray(state.stormDrainGrid) && state.stormDrainGrid.length === cols * rows ? state.stormDrainGrid : null,
    urban_drain_mm_hr: Number.isFinite(sc.urbanDrainMmHr) && sc.urbanDrainMmHr > 0 ? Math.min(200, sc.urbanDrainMmHr) : null,
    evaporation_mm_per_day: evapDay,
    observed_gauges: sc.startDry ? [] : (state.observedGauges || []),
    wind_x_m_per_s: sc.windX || 0,
    wind_y_m_per_s: 0,
    start_dry: Boolean(sc.startDry),
    enable_evaporation: Boolean(sc.enableEvap),
    enable_drainage: Boolean(sc.enableDrain),
    tide_mode: sc.tideMode || 'live',
  };
}

function applySimulateViewportBounds(_bounds) {
  if (!map) return;
  map.setMaxBounds(null);
}

function applyLoadedSimulation(grid, frames, runId, engineLabel, framesBuf = null) {
  state.grid = grid;
  state.frames = frames;
  if (framesBuf) state.lastFramesBuf = framesBuf;
  state.runId = runId;
  state.activeEngine = engineLabel || 'Server · F64';
  studioSlots.addSlot({
    id: state.lastCompareMode ? 'variant' : 'active',
    role: state.lastCompareMode ? 'variant' : 'active',
    label: state.lastCompareMode ? 'Variant B' : 'Active Simulation',
    runId,
    status: 'ready',
    fidelityPreset: state.simConfig.fidelityPreset || 'balanced',
    provenance: {
      fidelity_level: grid?.fidelity_level || null,
      initial_state_source: grid?.initial_state_source || null,
      approximation_policy: grid?.approximation_policy || null,
      terrain_provenance: grid?.terrain_provenance || grid?.metadata?.terrain_provenance || null,
      compute_backend: state.activeEngine,
    },
    active: true,
  });
  studioBus.emit('simulation:loaded', { runId, engine: state.activeEngine });
  if (!state.userOverrideCutoff && grid?.metadata?.dx_m) {
    state.displayPrefs.depthCutoffM = grid.metadata.dx_m >= 300 ? 0.15 : 0.08;
  }
  const nowFrameIdx = state.frames.findIndex((f) => (f?.time_s || 0) >= -1800);
  state.frameIdx = state.playing
    ? Math.min(Math.floor(state.frames.length * 0.72), state.frames.length - 1)
    : (nowFrameIdx >= 0 ? nowFrameIdx : 0);
  if (state.profile !== 'researcher' && state.spanHours > 0) {
    state.forecastHour = Math.round((state.frames[state.frameIdx]?.time_s || 0) / 3600);
  }
  rebuildBoundaryCellMask();
  seedParticles();
  ensureMapLayers();
  updateDomainOutline(state.grid.metadata.wgs84_bounds);
  if (state.profile === 'researcher' && map) {
    map.setMaxBounds(null);
  }
  lastRasterKey = '';

  const scrubber = $('scrubber');
  scrubber.max = String(Math.max(0, state.frames.length - 1));
  scrubber.value = String(state.frameIdx);
  if (state.profile === 'researcher') {
    state.forecastHour = null;
  }
  renderForecastSegments();
  updateHonestyPill();
  updateTimeReadout();
  syncDiffLayerVisibility();
  updateFloodPinsLayer();
  renderScenarioObjects();
  setLayer(state.layer);
}

const liveBasinLoading = new Set();

async function fetchOnePrecomputedLiveBasin(id) {
  if (!id || state.liveOverlays.has(id) || liveBasinLoading.has(id)) return false;
  liveBasinLoading.add(id);
  try {
    const metaItem = Array.isArray(state.liveBasinMeta)
      ? state.liveBasinMeta.find((m) => m && m.id === id)
      : null;
    const shouldFetchCtx = !metaItem || metaItem.has_context !== false;
    const [gResp, bResp, cResp] = await Promise.all([
      fetch(apiUrl(`api/v1/live/${encodeURIComponent(id)}/grid`)),
      fetch(apiUrl(`api/v1/live/${encodeURIComponent(id)}/frames.bin`)),
      shouldFetchCtx
        ? fetch(apiUrl(`api/v1/context?basin=${encodeURIComponent(id)}`)).catch(() => null)
        : Promise.resolve(null),
    ]);
    if (!gResp.ok || !bResp.ok) return false;
    const grid = await gResp.json();
    const frames = decodeFramesBin(await bResp.arrayBuffer());
    let rainGrid = null;
    if (cResp && cResp.ok) {
      try {
        const cJson = await cResp.json();
        rainGrid = cJson?.context?.spatial_rain_grid || null;
        const ap = cJson?.context?.alert_places;
        if (ap && typeof ap === 'object') {
          for (const [k, v] of Object.entries(ap)) {
            if (typeof v === 'string' && v) state.serverAlertPlaces.set(k, v);
          }
        }
      } catch (_) {}
    }
    if (frames.length) {
      const { dx_m, tier } = resolveLiveBasinResolution(grid);
      state.liveOverlays.set(id, { grid, frames, rainGrid, lastKey: '', dx_m, tier });
      updateHonestyPill();
      return true;
    }
  } catch (_) {
  } finally {
    liveBasinLoading.delete(id);
  }
  return false;
}

async function loadVisibleLiveBasins() {
  const meta = Array.isArray(state.liveBasinMeta) ? state.liveBasinMeta : [];
  if (!meta.length || !map) return;
  const vb = map.getBounds();
  const w = vb.getWest(), e = vb.getEast(), s = vb.getSouth(), n = vb.getNorth();
  const zoom = typeof map.getZoom === 'function' ? map.getZoom() : 7;
  const center = typeof map.getCenter === 'function' ? map.getCenter() : { lng: 0.5 * (w + e), lat: 0.5 * (s + n) };
  const isMobile = window.innerWidth <= 768 || (window.matchMedia && window.matchMedia('(pointer: coarse)').matches);
  const candidates = [];
  for (const item of meta) {
    if (!item || !item.id || state.liveOverlays.has(item.id) || liveBasinLoading.has(item.id)) continue;
    // Skip completely dry basins at overview zoom so mobile does not download 300+ MB of empty frames.
    const pk = Number(item.peak_depth_m);
    if (Number.isFinite(pk) && pk < 0.12 && zoom < 9.5) continue;
    const b = item.wgs84_bounds;
    if (!Array.isArray(b) || b.length !== 4 || !(b[2] < w || b[0] > e || b[3] < s || b[1] > n)) {
      const cx = Array.isArray(b) && b.length === 4 ? 0.5 * (b[0] + b[2]) : center.lng;
      const cy = Array.isArray(b) && b.length === 4 ? 0.5 * (b[1] + b[3]) : center.lat;
      candidates.push({ id: item.id, dist2: (cx - center.lng) ** 2 + (cy - center.lat) ** 2 });
    }
  }
  if (!candidates.length) return;
  candidates.sort((a, b) => a.dist2 - b.dist2);
  const maxActive = isMobile ? 8 : 34;
  const budget = Math.max(0, maxActive - state.liveOverlays.size);
  const visible = candidates.slice(0, isMobile ? Math.max(1, budget) : candidates.length).map((c) => c.id);
  const batchSize = isMobile ? 3 : 6;
  let loadedAny = false;
  for (let i = 0; i < visible.length; i += batchSize) {
    const chunk = visible.slice(i, i + batchSize);
    const res = await Promise.all(chunk.map(fetchOnePrecomputedLiveBasin));
    if (res.some(Boolean)) loadedAny = true;
  }
  if (loadedAny) {
    renderSecondaryLiveOverlays(true);
    refreshAlertsAndBeacons();
    updateLiveMetrics();
  }
}

async function loadAllPrecomputedLiveBasins(primaryBasinId) {
  try {
    const resp = await fetch(apiUrl('api/v1/live/basins'));
    if (!resp.ok) return;
    const data = await resp.json();
    const basins = Array.isArray(data?.basins) ? data.basins : [];
    const meta = Array.isArray(data?.meta) && data.meta.length
      ? data.meta
      : basins.map((id) => ({ id, wgs84_bounds: null }));
    state.liveBasinMeta = meta;
    if (map && !state._liveMoveHooked) {
      state._liveMoveHooked = true;
      map.on('moveend', () => {
        if (state.profile === 'public') loadVisibleLiveBasins();
      });
    }
    // Load viewport-intersecting catchments first (throttled to 6 concurrent fetches).
    await loadVisibleLiveBasins();
    // For compact catalogs (<= 24), also warm remaining off-screen catchments in batches of 6.
    if (basins.length <= 24) {
      const rest = basins.filter((id) => id && id !== primaryBasinId && !state.liveOverlays.has(id));
      for (let i = 0; i < rest.length; i += 6) {
        await Promise.all(rest.slice(i, i + 6).map(fetchOnePrecomputedLiveBasin));
      }
      renderSecondaryLiveOverlays(true);
      refreshAlertsAndBeacons();
      updateLiveMetrics();
    }
    if (typeof renderWeatherOverlay === 'function') renderWeatherOverlay();
  } catch (_) {}
}

async function tryLoadPrecomputedLive(basinId) {
  if (!basinId) return false;
  try {
    const [gridResp, binResp] = await Promise.all([
      fetch(apiUrl(`api/v1/live/${encodeURIComponent(basinId)}/grid`)),
      fetch(apiUrl(`api/v1/live/${encodeURIComponent(basinId)}/frames.bin`)),
    ]);
    if (!gridResp.ok || !binResp.ok) return false;
    const grid = await gridResp.json();
    const buf = await binResp.arrayBuffer();
    const frames = decodeFramesBin(buf);
    if (!frames.length) return false;
    state.liveBasinId = basinId;
    const primaryRain = state.serverContext?.context?.spatial_rain_grid || state.spatialRainGrid || null;
    const primaryPlaces = state.serverContext?.context?.alert_places;
    if (primaryPlaces && typeof primaryPlaces === 'object') {
      for (const [k, v] of Object.entries(primaryPlaces)) {
        if (typeof v === 'string' && v) state.serverAlertPlaces.set(k, v);
      }
    }
    const { dx_m, tier } = resolveLiveBasinResolution(grid);
    state.liveOverlays.set(basinId, { grid, frames, rainGrid: primaryRain, lastKey: '', dx_m, tier });
    // Pre-computed Live caches span 6 days (144 hours) from the latest forecast cycle
    state.spanHours = 144;
    const replayMs = (() => {
      const iso = new URLSearchParams(window.location.search).get('as_of') || wxAnim?.meta?.replay_now_utc;
      const p = iso ? Date.parse(iso) : NaN;
      return Number.isFinite(p) ? p : null;
    })();
    const cycleMs = Date.parse(state.serverContext?.context?.cycle_iso || '');
    const nowMs = getClockNowMs();
    const nowSnap15Ms = Math.floor(nowMs / 900_000) * 900_000;
    state.startEpochMs = replayMs !== null
      ? replayMs
      : ((Number.isFinite(cycleMs) && (nowMs - cycleMs) < 3 * 3600_000)
          ? Math.max(Math.floor(cycleMs / 900_000) * 900_000, nowSnap15Ms)
          : (Number.isFinite(cycleMs) ? Math.floor(cycleMs / 900_000) * 900_000 : nowSnap15Ms));
    renderForecastSegments();
    applyLoadedSimulation(grid, frames, grid.run_id || `live-${basinId}`, 'Live · Cached', buf);
    loadAllPrecomputedLiveBasins(basinId);
    return true;
  } catch (_) {
    return false;
  }
}

function initLiveTimelineWithoutF1() {
  state.liveBasinId = null;
  state.liveBasinMeta = [];
  state.grid = null;
  state.spanHours = 144;
  const replayMs = (() => {
    const iso = new URLSearchParams(window.location.search).get('as_of') || wxAnim?.meta?.replay_now_utc;
    const p = iso ? Date.parse(iso) : NaN;
    return Number.isFinite(p) ? p : null;
  })();
  const cycleMs = Date.parse(state.serverContext?.context?.cycle_iso || '');
  const nowMs = getClockNowMs();
  const nowSnap15Ms = Math.floor(nowMs / 900_000) * 900_000;
  state.startEpochMs = replayMs !== null
    ? replayMs
    : ((Number.isFinite(cycleMs) && (nowMs - cycleMs) < 3 * 3600_000)
        ? Math.max(Math.floor(cycleMs / 900_000) * 900_000, nowSnap15Ms)
        : (Number.isFinite(cycleMs) ? Math.floor(cycleMs / 900_000) * 900_000 : nowSnap15Ms));
  const emptyF32 = new Float32Array(0);
  state.frames = Array.from({ length: 49 }, (_, i) => ({
    time_s: i * 10800,
    depth: emptyF32,
    vx: emptyF32,
    vy: emptyF32,
  }));
  state.frameIdx = 0;
  state.forecastHour = 0;
  const scrubber = $('scrubber');
  if (scrubber) {
    scrubber.max = String(state.frames.length - 1);
    scrubber.value = '0';
  }
  renderForecastSegments();
  updateTimeReadout();
  if (typeof renderWeatherOverlay === 'function') renderWeatherOverlay();
  refreshAlertsAndBeacons();
  setStatus('Live · Weather & Alerts');
}

async function loadInitialLiveOrSim() {
  const qs = new URLSearchParams(window.location.search);
  const isAutoRunSim = qs.get('presentation') === '1' || qs.get('fixed') === '1';
  const hasSharedSimParams = qs.has('rain') || qs.has('drain_mm_hr') || qs.has('dur')
    || qs.has('stops') || qs.has('preset') || qs.has('manning') || qs.has('drain_score') || qs.has('compute');
  const isSimulateRoute = qs.get('tab') === 'simulate' || state.profile === 'researcher';
  const ctxBasin = state.serverContext?.context?.basin_id;
  if (!isAutoRunSim && !(isSimulateRoute && hasSharedSimParams)) {
    let availableBasins = null;
    try {
      const resp = await fetch(apiUrl('api/v1/live/basins'));
      if (resp.ok) {
        const data = await resp.json();
        if (Array.isArray(data?.basins)) availableBasins = data.basins;
      }
    } catch (_) {}
    const primaryBasin = Array.isArray(availableBasins)
      ? (ctxBasin && availableBasins.includes(ctxBasin) ? ctxBasin : (availableBasins[0] || null))
      : ctxBasin;
    if (primaryBasin && await tryLoadPrecomputedLive(primaryBasin)) {
      return;
    }
    if (!isSimulateRoute && Array.isArray(availableBasins) && availableBasins.length === 0) {
      initLiveTimelineWithoutF1();
      return;
    }
  }
  // In Simulate tab without presentation/fixed auto-run, wait for user to review and click Run Simulation
  if (isSimulateRoute && !isAutoRunSim) {
    if (hasSharedSimParams) {
      updateSimDraftSummary();
      openSimModal();
      if (typeof showToast === 'function') {
        showToast('Scenario loaded from link — review parameters and click Run Simulation.');
      }
    }
    return;
  }
  await runSimulation(false);
}

async function loadRun(runId) {
  const [gridResp, binResp] = await Promise.all([
    fetch(apiUrl(`api/v1/runs/${runId}/grid`)),
    fetch(apiUrl(`api/v1/runs/${runId}/frames.bin`)),
  ]);
  if (!gridResp.ok || !binResp.ok) throw new Error('Failed to load simulation frames');
  const grid = await gridResp.json();
  const buf = await binResp.arrayBuffer();
  const frames = decodeFramesBin(buf);
  applyLoadedSimulation(grid, frames, runId, 'Server · F64', buf);
}

function runBrowserSimulation(payload, abortSignal) {
  return new Promise((resolve, reject) => {
    if (abortSignal && abortSignal.aborted) {
      const err = new Error('Aborted');
      err.name = 'AbortError';
      reject(err);
      return;
    }
    if (!state.simWorker) {
      state.simWorker = new Worker(apiUrl('assets/sim-worker.js'), { type: 'module' });
    }
    const worker = state.simWorker;
    const id = ++state.simWorkerSeq;
    const cleanup = () => {
      worker.removeEventListener('message', onMsg);
      worker.removeEventListener('error', onErr);
      if (abortSignal) abortSignal.removeEventListener('abort', onAbort);
    };
    const onAbort = () => {
      cleanup();
      try { worker.terminate(); } catch (_) {}
      state.simWorker = null;
      const err = new Error('Aborted');
      err.name = 'AbortError';
      reject(err);
    };
    const onErr = (e) => {
      cleanup();
      try { worker.terminate(); } catch (_) {}
      state.simWorker = null;
      reject(new Error((e && e.message) || 'Browser WASM worker error'));
    };
    const onMsg = (e) => {
      const msg = e.data;
      if (!msg || msg.id !== id) return;
      if (msg.type === 'progress') {
        setSimProgress(msg.text || 'Solving in browser (WebGPU / WASM)…', 2, typeof msg.pct === 'number' ? msg.pct : null);
        return;
      }
      cleanup();
      if (!msg.ok) {
        reject(new Error(msg.error || 'Browser WASM solver error'));
        return;
      }
      try {
        const grid = JSON.parse(msg.gridJson);
        const frames = decodeFramesBin(msg.framesBuffer);
        resolve({ engine: msg.engine || 'WASM · F32', grid, frames, framesBuffer: msg.framesBuffer });
      } catch (parseErr) {
        reject(parseErr);
      }
    };
    worker.addEventListener('message', onMsg);
    worker.addEventListener('error', onErr);
    if (abortSignal) abortSignal.addEventListener('abort', onAbort, { once: true });
    worker.postMessage({
      id,
      payloadJson: JSON.stringify(payload),
      preferWebGpu: true,
    });
  });
}

function showToast(message, canRetry = false) {
  const bar = $('toast-bar');
  if (!bar) return;
  $('toast-text').textContent = message;
  $('btn-toast-retry').classList.toggle('hidden', !canRetry);
  bar.classList.remove('hidden');
  clearTimeout(bar._timer);
  if (!canRetry) {
    bar._timer = setTimeout(() => bar.classList.add('hidden'), 4200);
  }
}

let simProgressTimer = null;
let simProgressStartMs = 0;

function updateSimDraftSummary() {
  const el = $('sim-draft-summary');
  if (!el) return;
  const sc = state.simConfig;
  const validStops = normalizeStormStops(sc.stormStops);
  const modeStr = validStops.length > 0 && sc.mode !== 'stress'
    ? `Schedule (${validStops.length} stops)`
    : (sc.mode === 'stress'
      ? `${sc.stressMmDay}mm/d × ${sc.stressDays}d Stress`
      : (sc.mode === 'physics'
        ? `${sc.rainfallMmHr}mm/hr · ${sc.durationS}s`
        : `${sc.horizon || '2d'} Forecast`));
  const initStr = sc.startDry ? 'Dry t=0' : 'Live t=0';
  const drainStr = Number(sc.urbanDrainMmHr) > 0
    ? `Drain ${Math.round(sc.urbanDrainMmHr)} mm/hr`
    : `Drain ${Math.round((Number.isFinite(sc.stormDrainScore) ? sc.stormDrainScore : 0.5) * 100)}%`;
  const demTag = state.uploadedDem ? ' · Custom .ASC' : '';
  el.textContent = `${modeStr} · ${initStr} · ${drainStr}${demTag}`;
}

function escapeProvHtml(v) {
  return String(v ?? '').replace(/[&<>"']/g, (ch) => ({
    '&': '&amp;',
    '<': '&lt;',
    '>': '&gt;',
    '"': '&quot;',
    "'": '&#39;',
  }[ch]));
}

function updateSimProvenancePanel() {
  const body = $('sim-provenance-body');
  if (!body) return;
  const g = state.grid;
  if (!g) {
    body.textContent = 'No run provenance loaded.';
    return;
  }
  const fidelity = g.fidelity_level || 'l2-local-hydraulic-2d';
  const initSource = g.initial_state_source || (state.simConfig.startDry ? 'dry' : 'operational-checkpoint');
  const approx = g.approximation_policy || null;
  const tc = Number(approx?.time_compression);
  const isCompressed = Number.isFinite(tc) && tc > 1.001;
  const approxText = isCompressed
    ? `${tc.toFixed(1)}× time compression`
    : (approx?.is_approximated ? 'Approximated' : 'Exact (1.0×)');
  const approxNotes = Array.isArray(approx?.notes) && approx.notes.length > 0
    ? ` · ${approx.notes[0]}`
    : '';
  const tp = g.terrain_provenance;
  let terrainText = g.metadata?.terrain_provenance || 'global_dem';
  if (tp && typeof tp === 'object') {
    const resStr = Number.isFinite(Number(tp.native_resolution_m))
      ? ` (${Math.round(Number(tp.native_resolution_m))} m)`
      : '';
    terrainText = `${tp.source || terrainText}${resStr}`;
  } else if (typeof tp === 'string' && tp.trim()) {
    terrainText = tp;
  }
  const backend = state.activeEngine || 'Server · F64';
  body.innerHTML = `
    <div class="sim-prov-row"><span class="sim-prov-k">Fidelity</span><span class="sim-prov-v">${escapeProvHtml(fidelity)}</span></div>
    <div class="sim-prov-row"><span class="sim-prov-k">Initial state</span><span class="sim-prov-v">${escapeProvHtml(initSource)}</span></div>
    <div class="sim-prov-row"><span class="sim-prov-k">Approximation</span><span class="sim-prov-v${isCompressed ? ' sim-prov-warn' : ''}">${escapeProvHtml(approxText + approxNotes)}</span></div>
    <div class="sim-prov-row"><span class="sim-prov-k">Terrain</span><span class="sim-prov-v">${escapeProvHtml(terrainText)}</span></div>
    <div class="sim-prov-row"><span class="sim-prov-k">Compute</span><span class="sim-prov-v">${escapeProvHtml(backend)}</span></div>
  `;
}

function updateSimResultMeta() {
  const el = $('sim-result-meta');
  if (el) {
    const m = state.grid?.metadata;
    const gridStr = m ? `${m.cols}×${m.rows} · ${Math.round(m.dx_m)}m` : '—';
    const eng = state.activeEngine || 'Solved';
    const massOk = state.grid?.budget_assessment?.passed !== false ? 'Mass OK' : 'Mass Warn';
    el.textContent = `${eng} · ${gridStr} · ${massOk}`;
  }
  updateSimProvenancePanel();
}

function setSimPhase(phase) {
  const next = (phase === 'solving' || phase === 'results') ? phase : 'draft';
  state.simPhase = next;
  document.documentElement.dataset.simPhase = next;
  const badge = $('sim-phase-badge');
  if (badge) {
    badge.className = `sim-phase-badge ${next === 'results' ? 'results' : 'draft'}`;
    badge.textContent = next === 'results' ? 'Results (Read-Only)' : (next === 'solving' ? 'Solving…' : 'Draft Setup');
  }
  $('sim-phase-draft')?.classList.toggle('hidden', next === 'results');
  $('sim-phase-results')?.classList.toggle('hidden', next !== 'results');
  if (next === 'draft') {
    updateSimDraftSummary();
    if (state.profile === 'researcher' && (state.tool === 'inspect' || state.tool === 'xsection')) {
      setTool(null);
    }
    if ($('inspector')) $('inspector').classList.add('hidden');
    $('sim-dir-drawer')?.classList.add('hidden');
  } else if (next === 'results') {
    updateSimResultMeta();
    if (state.profile === 'researcher' && state.tool && !['inspect', 'xsection'].includes(state.tool)) {
      setTool(null);
    }
  }
  updateToolHud();
}

function setSimProgress(text, stageIdx = -1, pct = null) {
  const overlay = $('sim-progress');
  if (!overlay) return;
  if (!text) {
    overlay.classList.add('hidden');
    if (simProgressTimer) {
      clearInterval(simProgressTimer);
      simProgressTimer = null;
    }
    return;
  }
  const fb = $('forecast-bar');
  const tl = $('timeline');
  const barVisible = [fb, tl].some((el) => el && !el.classList.contains('hidden') && window.getComputedStyle(el).display !== 'none');
  overlay.classList.toggle('has-bottom-bar', barVisible);

  if ($('sim-progress-text')) $('sim-progress-text').textContent = text;
  const fill = $('sim-prog-fill');
  const pctEl = $('sim-prog-pct');
  const resolvedPct = (typeof pct === 'number' && Number.isFinite(pct))
    ? Math.max(0, Math.min(100, pct))
    : (stageIdx === 3 ? 92 : null);
  if (fill) {
    if (resolvedPct !== null) {
      fill.classList.remove('indeterminate');
      fill.style.width = `${resolvedPct.toFixed(1)}%`;
    } else {
      fill.classList.add('indeterminate');
      fill.style.width = '';
    }
  }
  if (pctEl) {
    pctEl.textContent = resolvedPct !== null ? `${Math.round(resolvedPct)}%` : '';
  }
  if (overlay.classList.contains('hidden')) {
    simProgressStartMs = performance.now();
    if ($('sim-elapsed')) $('sim-elapsed').textContent = '00:00.0';
    if (simProgressTimer) clearInterval(simProgressTimer);
    simProgressTimer = setInterval(() => {
      const sec = (performance.now() - simProgressStartMs) / 1000;
      const m = Math.floor(sec / 60);
      const s = sec - m * 60;
      if ($('sim-elapsed')) {
        $('sim-elapsed').textContent = `${String(m).padStart(2, '0')}:${s < 10 ? '0' : ''}${s.toFixed(1)}`;
      }
    }, 100);
  }
  if (stageIdx >= 0) {
    for (let i = 0; i < 4; i++) {
      const stepEl = $(`sim-step-${i}`);
      if (!stepEl) continue;
      stepEl.classList.toggle('done', i < stageIdx);
      stepEl.classList.toggle('active', i === stageIdx);
    }
  }
  overlay.classList.remove('hidden');
}

async function runSimulation(compareMode) {
  if (state.serverConfig?.features?.allow_simulation === false) {
    return;
  }
  if (state.activeAbort) {
    try { state.activeAbort.abort(); } catch (_) {}
  }
  const abort = new AbortController();
  state.activeAbort = abort;
  state.lastCompareMode = Boolean(compareMode);
  const wasPlaying = state.playing;
  state.playing = false;
  if ($('btn-play')) $('btn-play').textContent = '▶';
  if ($('fb-play')) $('fb-play').textContent = '▶';
  if (state.profile === 'researcher') setSimPhase('solving');

  const btn = compareMode ? $('btn-compare') : $('btn-run');
  const orig = btn ? btn.innerHTML : '';
  if (btn) {
    btn.disabled = true;
    btn.innerHTML = '<span class="spinner"></span>Solving…';
  }
  setSimProgress('Sampling terrain DEM…', 0);
  let solvedOk = false;
  try {
    let payload = await buildRequestPayload({ targetBackend: compareMode ? 'server' : null });
    if (abort.signal.aborted) return;
    setSimProgress('Applying rainfall & tide forcing…', 1);
    setSimProgress(compareMode ? 'Solving Baseline vs Intervention…' : 'Solving 2D shallow water…', 2);
    if (compareMode) {
      // Cap interactive compare window to 24h (360s, <=240x) so Baseline vs Intervention solves in <2s
      if (payload.spatial_rain_grid && Array.isArray(payload.spatial_rain_grid.hourly_mm)) {
        const hrs = payload.spatial_rain_grid.hourly_mm[0]?.length || 0;
        if (hrs > 24 && payload.duration_s > 600) {
          payload.spatial_rain_grid = {
            ...payload.spatial_rain_grid,
            hourly_mm: payload.spatial_rain_grid.hourly_mm.map((row) => row.slice(0, 24)),
          };
          payload.duration_s = 360;
        }
      }
      if (Array.isArray(payload.hourly_rain_mm) && payload.hourly_rain_mm.length > 24 && payload.duration_s > 600) {
        payload.hourly_rain_mm = payload.hourly_rain_mm.slice(0, 24);
        payload.duration_s = 360;
      }
      const resp = await fetch(apiUrl('api/v1/compare'), {
        method: 'POST',
        headers: { 'content-type': 'application/json' },
        body: JSON.stringify(payload),
        signal: abort.signal,
      });
      if (!resp.ok) throw new Error(await parseErrorText(resp));
      state.diffData = await resp.json();
      state.xsecPts = [];
      state.selectedCell = null;
      state.frameRasterCache.clear();
      setSimProgress('Loading frames…');
      studioSlots.addSlot({
        id: 'baseline',
        role: 'baseline',
        label: 'Baseline A',
        runId: state.diffData.baseline_run_id,
        status: 'ready',
        fidelityPreset: state.simConfig.fidelityPreset || 'balanced',
        active: false,
      });
      await loadRun(state.diffData.intervention_run_id);
      state.staticVectorsDirty = true;
      setLayer('diff');
      $('inspector').classList.remove('hidden');
      $('inspector-svg').classList.add('hidden');
      const isPres = document.documentElement.dataset.presentation === 'true';
      if ($('btn-inspector-pin')) $('btn-inspector-pin').classList.toggle('hidden', isPres);
      const isBreach = state.baselineInterventions.length > 0;
      const breachedCells = Math.max(0, state.baselineInterventions.length - state.interventions.length);
      $('inspector-title').textContent = isBreach ? 'Bund Breach Δh Impact' : 'Intervention Δh Impact';
      const variantMax = state.grid?.envelope?.max_depth_m || [];
      const deltaArr = state.diffData.delta_max_depth_m || [];
      const baselineMax = new Float32Array(Math.min(variantMax.length, deltaArr.length));
      for (let i = 0; i < baselineMax.length; i++) {
        baselineMax[i] = Math.max(0, (Number(variantMax[i]) || 0) - (Number(deltaArr[i]) || 0));
      }
      const impact = computeAdverseImpactSummary(
        baselineMax,
        variantMax,
        state.grid?.metadata?.dx_m || 30.0,
        state.displayPrefs.depthCutoffM || 0.08,
      );
      const areaRedLabel = `${impact.areaReductionPct >= 0 ? '−' : '+'}${Math.abs(impact.areaReductionPct).toFixed(1)}% (${impact.baselineFloodedKm2.toFixed(2)} → ${impact.variantFloodedKm2.toFixed(2)} km²)`;
      const newlyFloodedHtml = impact.newlyFloodedKm2 > 0
        ? `<div class="mini-stat"><div class="mini-k">Newly flooded area</div><div class="mini-v bad">${impact.newlyFloodedKm2.toFixed(2)} km² (+${fmtDepth(impact.maxIncreaseM, 2)})</div></div>`
        : '';
      const earthworkRow = isBreach
        ? `<div class="mini-stat"><div class="mini-k">Breach Gap</div><div class="mini-v bad">${breachedCells} cells removed</div></div>`
        : `<div class="mini-stat"><div class="mini-k">Earthwork</div><div class="mini-v">${Math.round(state.diffData.earthwork.fill_volume_m3).toLocaleString()} m³ fill</div></div>`;
      $('inspector-stats').innerHTML = `
        <div class="mini-stat"><div class="mini-k">Flooded area reduced</div><div class="mini-v ${impact.areaReductionPct >= 0 ? 'good' : 'bad'}">${areaRedLabel}</div></div>
        ${newlyFloodedHtml}
        <div class="mini-stat"><div class="mini-k">${isBreach ? 'River Drawdown' : 'Protected'}</div><div class="mini-v good">${state.diffData.improved_cells} cells (−${fmtDepth(state.diffData.max_reduction_m, 2)})</div></div>
        <div class="mini-stat"><div class="mini-k">Worsened</div><div class="mini-v bad">${state.diffData.worsened_cells} cells (+${fmtDepth(state.diffData.max_worsening_m, 2)})</div></div>
        ${earthworkRow}
        <div class="mini-stat"><div class="mini-k">Mass Check</div><div class="mini-v good">${state.diffData.conservation_valid ? 'PASS' : 'FAIL'}</div></div>
      `;
    } else {
      state.diffData = null;
      const canUseBrowser =
        !state.fixedView &&
        !payload.ascii_dem &&
        state.simConfig.compute === 'auto' &&
        state.wasmAvailable &&
        typeof Worker !== 'undefined';

      let browserRes = null;
      if (canUseBrowser) {
        try {
          setSimProgress('Solving in browser (WebGPU / WASM)…');
          browserRes = await runBrowserSimulation(payload, abort.signal);
        } catch (browserErr) {
          if (browserErr && browserErr.name === 'AbortError') throw browserErr;
          state.wasmAvailable = false;
          setSimProgress('Falling back to Server F64…');
        }
      }

      if (browserRes) {
        state.frameRasterCache.clear();
        applyLoadedSimulation(browserRes.grid, browserRes.frames, browserRes.grid.run_id, browserRes.engine, browserRes.framesBuffer);
        if (!state.fixedView && !state.boundaryGrid) {
          const [minLon, minLat, maxLon, maxLat] = browserRes.grid.metadata.wgs84_bounds;
          map.flyTo({
            center: [(minLon + maxLon) * 0.5, (minLat + maxLat) * 0.5],
            zoom: 14.4,
            pitch: state.is3D ? 48 : 0,
            duration: 800,
          });
        }
      } else {
        const maxServerCells = studioCapabilities.get().max_sim_cells_server;
        if (!state.boundaryGrid && payload.cols * payload.rows > maxServerCells) {
          const clamped = resolveActiveFidelity('server');
          updateFidelityPresetNote(clamped);
          setSimProgress(`Clamping to ${clamped.cols}×${clamped.rows} for Server F64…`, 0);
          payload = await buildRequestPayload({ targetBackend: 'server' });
          if (abort.signal.aborted) return;
        }
        const allowAsyncJobs = state.serverConfig?.features?.allow_async_jobs !== false;
        const useAsyncJob = allowAsyncJobs && (payload.duration_s > 900 || payload.cols * payload.rows > 8192);
        let summary = null;
        if (!useAsyncJob) {
          const resp = await fetch(apiUrl('api/v1/simulations'), {
            method: 'POST',
            headers: { 'content-type': 'application/json' },
            body: JSON.stringify(payload),
            signal: abort.signal,
          });
          if (resp.status === 408 && allowAsyncJobs) {
            setSimProgress('Long run queued as async basin job…');
          } else if (!resp.ok) {
            throw new Error(await parseErrorText(resp));
          } else {
            summary = await resp.json();
          }
        }
        if (!summary && allowAsyncJobs) {
          const jobResp = await fetch(apiUrl('api/v1/jobs'), {
            method: 'POST',
            headers: { 'content-type': 'application/json' },
            body: JSON.stringify(payload),
            signal: abort.signal,
          });
          if (!jobResp.ok) throw new Error(await parseErrorText(jobResp));
          const job = await jobResp.json();
          const jobId = job.job_id;
          const onCancelJob = () => {
            fetch(apiUrl(`api/v1/jobs/${jobId}/cancel`), { method: 'POST' }).catch(() => {});
          };
          abort.signal.addEventListener('abort', onCancelJob, { once: true });
          try {
            while (true) {
              if (abort.signal.aborted) {
                const err = new Error('Aborted');
                err.name = 'AbortError';
                throw err;
              }
              const pollResp = await fetch(apiUrl(`api/v1/jobs/${jobId}`), { signal: abort.signal });
              if (!pollResp.ok) throw new Error(await parseErrorText(pollResp));
              const rec = await pollResp.json();
              if (rec.status === 'completed' && rec.summary) {
                summary = rec.summary;
                break;
              }
              if (rec.status === 'failed') {
                throw new Error(rec.error || 'Async basin job failed');
              }
              if (rec.status === 'cancelled') {
                const err = new Error('Aborted');
                err.name = 'AbortError';
                throw err;
              }
              const pctVal = Number(rec.progress_pct || 0);
              setSimProgress(`Solving basin job… ${Math.round(pctVal)}%`, 2, pctVal);
              await new Promise((r) => setTimeout(r, 450));
            }
          } finally {
            abort.signal.removeEventListener('abort', onCancelJob);
          }
        }
        state.frameRasterCache.clear();
        setSimProgress('Loading frames & rendering…', 3);
        await loadRun(summary.run_id);
        if (!state.fixedView && !state.boundaryGrid) {
          const [minLon, minLat, maxLon, maxLat] = summary.wgs84_bounds;
          map.flyTo({
            center: [(minLon + maxLon) * 0.5, (minLat + maxLat) * 0.5],
            zoom: 14.4,
            pitch: state.is3D ? 48 : 0,
            duration: 800,
          });
        }
      }
    }
    solvedOk = true;
  } catch (err) {
    if (err && err.name === 'AbortError') {
      showToast('Simulation cancelled — draft edits preserved.');
    } else {
      showToast(`Simulation error: ${String(err.message || err).slice(0, 140)}`, true);
    }
  } finally {
    if (state.activeAbort === abort) state.activeAbort = null;
    setSimProgress(null);
    if (btn) {
      btn.disabled = false;
      btn.innerHTML = orig;
    }
    if (state.profile === 'researcher') {
      if (solvedOk) {
        setSimPhase('results');
        await autoSaveCompletedRun();
      } else {
        setSimPhase('draft');
      }
    } else if (wasPlaying && solvedOk) {
      state.playing = true;
    }
  }
}

async function parseErrorText(resp) {
  const txt = await resp.text();
  try {
    const j = JSON.parse(txt);
    if (j && j.error) return j.error;
  } catch (_) {}
  return txt || `HTTP ${resp.status}`;
}

function getCurrentForecastHourIdx(nHours, frameIdx, frameCount) {
  if (!(nHours > 0)) return 0;
  if (state.spanHours > 0 && Number.isFinite(state.forecastHour)) {
    return Math.min(nHours - 1, Math.max(0, Math.round(state.forecastHour)));
  }
  const frac = frameCount > 1 ? Math.min(frameIdx, frameCount - 1) / (frameCount - 1) : 0;
  return Math.min(nHours - 1, Math.floor(frac * nHours));
}

function samplePointRainMmHr(rainGrid, bBounds, lon, lat) {
  const nFrames = state.frames.length;
  const fIdx = Math.min(state.frameIdx, Math.max(0, nFrames - 1));
  const usePeakEnv = Boolean(state.envelopeMode);
  if (rainGrid && Array.isArray(rainGrid.hourly_mm) && rainGrid.hourly_mm.length && bBounds) {
    const nx = rainGrid.nx || 1;
    const ny = rainGrid.ny || 1;
    const nHours = rainGrid.hourly_mm[0]?.length || 0;
    if (nHours > 0) {
      const [bMinLon, bMinLat, bMaxLon, bMaxLat] = bBounds;
      const fx = Math.min(nx - 1, Math.max(0, ((lon - bMinLon) / Math.max(1e-6, bMaxLon - bMinLon)) * nx - 0.5));
      const fy = Math.min(ny - 1, Math.max(0, ((bMaxLat - lat) / Math.max(1e-6, bMaxLat - bMinLat)) * ny - 0.5));
      const i0 = Math.floor(fx), i1 = Math.min(nx - 1, i0 + 1), tx = fx - i0;
      const j0 = Math.floor(fy), j1 = Math.min(ny - 1, j0 + 1), ty = fy - j0;
      const hIdx = getCurrentForecastHourIdx(nHours, fIdx, nFrames);
      const valAt = (j, i) => {
        const arr = rainGrid.hourly_mm[j * nx + i];
        if (!arr || !arr.length) return 0;
        if (usePeakEnv) {
          let s = 0;
          for (let k = 0; k < nHours; k++) s += (arr[k] || 0);
          return s / nHours;
        }
        return arr[hIdx] || 0;
      };
      const v00 = valAt(j0, i0), v10 = valAt(j0, i1), v01 = valAt(j1, i0), v11 = valAt(j1, i1);
      return (1 - ty) * ((1 - tx) * v00 + tx * v10) + ty * ((1 - tx) * v01 + tx * v11);
    }
  }
  return computeViewportAvgRainMmHr();
}

function sampleRainGridInBounds(rainGrid, bBounds, vBounds, frameIdx, frameCount, usePeakEnv) {
  if (!rainGrid || !Array.isArray(rainGrid.hourly_mm) || !rainGrid.hourly_mm.length) return null;
  const nx = rainGrid.nx || 1;
  const ny = rainGrid.ny || 1;
  const nHours = rainGrid.hourly_mm[0]?.length || 0;
  if (!nHours) return null;
  const hIdx = getCurrentForecastHourIdx(nHours, frameIdx, frameCount);
  const [bMinLon, bMinLat, bMaxLon, bMaxLat] = bBounds;
  let sum = 0;
  let cnt = 0;
  for (let j = 0; j < ny; j++) {
    const lat = bMaxLat - ((j + 0.5) / ny) * (bMaxLat - bMinLat);
    if (vBounds && (lat < vBounds.s || lat > vBounds.n)) continue;
    for (let i = 0; i < nx; i++) {
      const lon = bMinLon + ((i + 0.5) / nx) * (bMaxLon - bMinLon);
      if (vBounds && (lon < vBounds.w || lon > vBounds.e)) continue;
      const arr = rainGrid.hourly_mm[j * nx + i];
      if (!arr) continue;
      if (usePeakEnv) {
        let pSum = 0;
        for (let k = 0; k < nHours; k++) pSum += (arr[k] || 0);
        sum += pSum / nHours;
      } else {
        sum += (arr[hIdx] || 0);
      }
      cnt++;
    }
  }
  return cnt > 0 ? { sum, cnt } : null;
}

function computeViewportAvgRainMmHr() {
  if (state.profile === 'researcher' && Array.isArray(state.activeStormStops) && state.activeStormStops.length > 0) {
    const stops = state.activeStormStops;
    if (state.envelopeMode) {
      return Math.max(0, ...stops.map((s) => Number(s.rain_mm_hr) || 0));
    }
    const totalStormMin = Math.max(1, ...stops.map((s) => Number(s.end_min) || 0));
    const idx = Math.min(state.frameIdx, Math.max(0, state.frames.length - 1));
    const curS = state.frames[idx]?.time_s || 0;
    const totS = Math.max(1, state.frames[state.frames.length - 1]?.time_s || 1);
    const tMin = (curS / totS) * totalStormMin;
    return evaluateStormStopsAt(stops, tMin);
  }
  if (state.profile === 'researcher' && Array.isArray(state.activeSimHourlyRainMm) && state.activeSimHourlyRainMm.length > 0) {
    const arr = state.activeSimHourlyRainMm;
    if (state.envelopeMode) {
      return Math.max(0, ...arr);
    }
    const nFrames = Math.max(1, state.frames.length);
    const fIdx = Math.min(state.frameIdx, nFrames - 1);
    const frac = nFrames > 1 ? fIdx / (nFrames - 1) : 0;
    const hIdx = Math.min(arr.length - 1, Math.floor(frac * arr.length));
    return Math.max(0, Number(arr[hIdx]) || 0);
  }
  if (map && typeof sampleGlobalRainMmHr === 'function') {
    if (!wxAnim.meta) {
      if (typeof ensureGlobalWeatherMeta === 'function') ensureGlobalWeatherMeta();
    } else {
      const stepH = pickGlobalStepH(wxAnim.meta);
      if (!wxAnim.stepCache.has(stepH)) {
        if (typeof ensureGlobalWeatherStep === 'function') ensureGlobalWeatherStep(stepH);
      } else {
        const vb = map.getBounds();
        const w = vb.getWest(), e = vb.getEast(), s = Math.max(-85, vb.getSouth()), n = Math.min(85, vb.getNorth());
        const nx = 9, ny = 7;
        const geom = state.boundaryGeoJson || null;
        let sum = 0, cnt = 0, allSum = 0, allCnt = 0;
        for (let j = 0; j < ny; j++) {
          const lat = s + ((j + 0.5) / ny) * (n - s);
          for (let i = 0; i < nx; i++) {
            const lon = w + ((i + 0.5) / nx) * (e - w);
            const v = sampleGlobalRainMmHr(lon, lat);
            if (v !== null && Number.isFinite(v)) {
              allSum += v; allCnt++;
              if (!geom || pointInGeom(lon, lat, geom)) { sum += v; cnt++; }
            }
          }
        }
        if (cnt > 0) return sum / cnt;
        if (allCnt > 0) return allSum / allCnt;
      }
    }
  }
  const nFrames = state.frames.length;
  const fIdx = Math.min(state.frameIdx, Math.max(0, nFrames - 1));
  const usePeakEnv = Boolean(state.envelopeMode);
  if (state.profile === 'public' && map && state.liveOverlays.size > 0) {
    const vb = map.getBounds();
    const vBounds = { w: vb.getWest(), e: vb.getEast(), s: vb.getSouth(), n: vb.getNorth() };
    let totalSum = 0;
    let totalCnt = 0;
    for (const [, ov] of state.liveOverlays.entries()) {
      const m = ov.grid?.metadata;
      if (!m || !ov.rainGrid) continue;
      const [bMinLon, bMinLat, bMaxLon, bMaxLat] = m.wgs84_bounds;
      if (bMaxLon < vBounds.w || bMinLon > vBounds.e || bMaxLat < vBounds.s || bMinLat > vBounds.n) continue;
      const res = sampleRainGridInBounds(ov.rainGrid, m.wgs84_bounds, vBounds, fIdx, ov.frames?.length || nFrames, usePeakEnv);
      if (res) { totalSum += res.sum; totalCnt += res.cnt; }
    }
    if (totalCnt > 0) return totalSum / totalCnt;
    // Zoomed tighter than one NWP sample point: pick nearest point in enclosing basin
    const ctr = map.getCenter();
    for (const [, ov] of state.liveOverlays.entries()) {
      const m = ov.grid?.metadata;
      if (!m || !ov.rainGrid) continue;
      const [bMinLon, bMinLat, bMaxLon, bMaxLat] = m.wgs84_bounds;
      if (ctr.lng < bMinLon || ctr.lng > bMaxLon || ctr.lat < bMinLat || ctr.lat > bMaxLat) continue;
      const nx = ov.rainGrid.nx || 1;
      const ny = ov.rainGrid.ny || 1;
      const i = Math.min(nx - 1, Math.max(0, Math.floor(((ctr.lng - bMinLon) / (bMaxLon - bMinLon)) * nx)));
      const j = Math.min(ny - 1, Math.max(0, Math.floor(((bMaxLat - ctr.lat) / (bMaxLat - bMinLat)) * ny)));
      const arr = ov.rainGrid.hourly_mm?.[j * nx + i];
      if (arr && arr.length) {
        if (usePeakEnv) return arr.reduce((a, b) => a + (b || 0), 0) / arr.length;
        const nH = arr.length;
        const frac = nFrames > 1 ? fIdx / (nFrames - 1) : 0;
        return arr[Math.min(nH - 1, Math.floor(frac * nH))] || 0;
      }
    }
    return 0;
  }
  if (state.spatialRainGrid && Array.isArray(state.spatialRainGrid.hourly_mm) && state.spatialRainGrid.hourly_mm.length > 0 && nFrames > 0) {
    const nHours = state.spatialRainGrid.hourly_mm[0].length;
    const frac = nFrames > 1 ? fIdx / (nFrames - 1) : 0;
    const hIdx = Math.min(nHours - 1, Math.floor(frac * nHours));
    let sum = 0;
    for (const pt of state.spatialRainGrid.hourly_mm) {
      if (usePeakEnv) {
        let s = 0;
        for (let k = 0; k < nHours; k++) s += (pt[k] || 0);
        sum += s / nHours;
      } else {
        sum += (pt[hIdx] || 0);
      }
    }
    return sum / state.spatialRainGrid.hourly_mm.length;
  }
  if (state.hourlyRainMm && state.hourlyRainMm.length > 0 && nFrames > 0) {
    if (usePeakEnv) return state.hourlyRainMm.reduce((a, b) => a + (b || 0), 0) / state.hourlyRainMm.length;
    const frac = nFrames > 1 ? fIdx / (nFrames - 1) : 0;
    return state.hourlyRainMm[Math.min(state.hourlyRainMm.length - 1, Math.floor(frac * state.hourlyRainMm.length))] || 0;
  }
  if (state.profile === 'public') return 0;
  return state.simConfig.rainfallMmHr || 0;
}

function updateFrameTelemetry() {
  if (!map) return;
  const el = $('telemetry');
  if (!el) return;
  const isPres = document.documentElement.dataset.presentation === 'true';
  if (state.profile === 'public' && !isPres) {
    // Keep Live bottom-left clean while scrubbing; Avg Rainfall is shown in Area Flood Index.
    el.textContent = 'Hover map to inspect';
    return;
  }
  const c = map.getCenter();
  const z = map.getZoom();
  const rainRate = computeViewportAvgRainMmHr();
  const rainPart = state.profile === 'public'
    ? `${fmtRain(rainRate, 1)} NWP`
    : fmtRain(rainRate, 0);
  const wind = state.simConfig.windX || 0;
  const windPart = wind > 0 ? ` · ${fmtSpeed(wind, 0)}` : '';
  el.textContent = isPres
    ? `${c.lat.toFixed(2)}°, ${c.lng.toFixed(2)}° · z${z.toFixed(1)} · ${rainPart}${windPart}`
    : `${c.lat.toFixed(2)}°, ${c.lng.toFixed(2)}° · ${rainPart}${windPart}`;
}

function getProductCapabilities() {
  if (map && state.liveOverlays && state.liveOverlays.size > 0) {
    const c = map.getCenter();
    if (c && Number.isFinite(c.lng) && Number.isFinite(c.lat)) {
      let best = null;
      let bestDx = Infinity;
      for (const ov of state.liveOverlays.values()) {
        const b = ov?.grid?.metadata?.wgs84_bounds;
        if (!Array.isArray(b) || b.length !== 4) continue;
        if (c.lng < b[0] || c.lng > b[2] || c.lat < b[1] || c.lat > b[3]) continue;
        const caps = ov.grid?.metadata?.product_capabilities || ov.grid?.product_capabilities || null;
        if (!caps) continue;
        const dx = Number.isFinite(ov.dx_m) ? ov.dx_m : Number(ov.grid?.metadata?.dx_m || Infinity);
        if (dx < bestDx) {
          bestDx = dx;
          best = caps;
        }
      }
      if (best) return best;
    }
  }
  return state.grid?.metadata?.product_capabilities || state.grid?.product_capabilities || null;
}

function isLayerAvailable(layer) {
  const caps = getProductCapabilities();
  if (!caps) return true;
  if (layer === 'velocity') return caps.velocity_available !== false;
  if (layer === 'hazard') return caps.hazard_available !== false;
  if (layer === 'arrival') return caps.arrival_time_available !== false;
  return true;
}

function syncLayerCapabilityButtons() {
  let fellBack = false;
  document.querySelectorAll('[data-layer]').forEach((el) => {
    const l = el.dataset.layer;
    if (l === 'depth' || l === 'diff') return;
    const avail = isLayerAvailable(l);
    el.disabled = !avail;
    el.classList.toggle('unavailable', !avail);
    el.setAttribute('aria-disabled', String(!avail));
    el.style.opacity = avail ? '' : '0.45';
    el.style.cursor = avail ? '' : 'not-allowed';
    if (!avail) {
      el.title = 'Unavailable in observation projection mode';
      if (state.layer === l) fellBack = true;
    } else if (el.title === 'Unavailable in observation projection mode') {
      el.title = '';
    }
  });
  if (fellBack && state.layer !== 'depth') {
    setLayer('depth');
  }
}

function updateHonestyPill() {
  const pill = $('honesty-pill');
  const txt = $('honesty-text');
  if (!state.grid) return;
  syncLayerCapabilityButtons();
  const caps = getProductCapabilities();
  if (caps && (caps.water_balance_applicable === false || caps.hydraulic_simulation === false)) {
    const demM = Number.isFinite(Number(caps.source_dem_resolution_m))
      ? Math.round(Number(caps.source_dem_resolution_m))
      : 30;
    const rawDx = Number.isFinite(Number(caps.analytical_grid_resolution_m))
      ? Number(caps.analytical_grid_resolution_m)
      : Number(state.grid?.metadata?.dx_m);
    const dxLabel = Number.isFinite(rawDx) && rawDx > 0 ? ` · Grid ${Math.round(rawDx)} m` : '';
    pill.classList.remove('fail');
    pill.title = `DEM ${demM} m${dxLabel} · Observation projection (non-conservative terrain view)`;
    txt.textContent = 'Live · Observation Projection';
    updateFrameTelemetry();
    return;
  }
  const ok = state.grid.budget_assessment?.passed !== false;
  const res = Math.abs(Number(state.grid.water_budget?.residual_m3 || 0));
  const prov = state.grid.metadata.terrain_provenance;
  const isPres = document.documentElement.dataset.presentation === 'true';
  const isLivePublic = state.profile === 'public';
  const demTag = isLivePublic
    ? 'Live · Precalculated'
    : isPres
      ? (prov === 'BrowserTerrariumScreening' ? 'Terrarium 30m' : prov === 'UploadedAsciiDem' ? 'Uploaded .ASC' : String(prov || '').includes('Copernicus') ? 'Copernicus 30m' : 'Synthetic DEM')
      : (prov === 'BrowserTerrariumScreening' ? '30m DEM' : prov === 'UploadedAsciiDem' ? '.ASC DEM' : String(prov || '').includes('Copernicus') ? 'Copernicus 30m' : 'Synthetic');
  pill.classList.toggle('fail', !ok);
  pill.title = isLivePublic
    ? `Live precalculated Obs / NOW / Forecast · Mass residual: ${res.toExponential(1)} m³`
    : `Engine: ${state.activeEngine} · Mass residual: ${res.toExponential(1)} m³ (screening only)`;
  const massTag = ok ? `Mass OK` : `Mass FAIL`;
  txt.textContent = isPres
    ? `${demTag} screening · Mass ${ok ? 'OK' : 'FAIL'}`
    : `${demTag} · ${massTag}`;
  updateFrameTelemetry();
}

function fmtMMSS(sec) {
  const s = Math.max(0, Math.round(sec));
  const m = Math.floor(s / 60);
  const rem = s % 60;
  return `${String(m).padStart(2, '0')}:${String(rem).padStart(2, '0')}`;
}

function fmtCalendarTime(epochMs, tzLabel) {
  const p = getTimePartsInTz(epochMs);
  const label = tzLabel || p.tzShort;
  return `${p.year}-${p.month}-${p.day} ${String(p.h24).padStart(2, '0')}:${String(p.mi).padStart(2, '0')}:${String(p.sec).padStart(2, '0')} ${label}`;
}

const DAYS_SHORT = ['Sun', 'Mon', 'Tue', 'Wed', 'Thu', 'Fri', 'Sat'];

function fmtCalloutTime(epochMs, tzLabel) {
  const p = getTimePartsInTz(epochMs);
  const label = tzLabel || p.tzShort;
  if (state.displayPrefs.clock === '24h') {
    return `${p.weekday} ${p.dayNum} · ${String(p.h24).padStart(2, '0')}:${String(p.mi).padStart(2, '0')} ${label}`;
  }
  const ampm = p.h24 >= 12 ? 'PM' : 'AM';
  const h12 = p.h24 % 12 || 12;
  const minPart = p.mi === 0 ? '' : `:${String(p.mi).padStart(2, '0')}`;
  return `${p.weekday} ${p.dayNum} · ${h12}${minPart} ${ampm} ${label}`;
}

function renderTimelineRainSparkline() {
  const svg = $('timeline-rain-svg');
  if (!svg) return;
  const W = 200;
  const H = 18;
  const stops = Array.isArray(state.activeStormStops) && state.activeStormStops.length > 0
    ? state.activeStormStops
    : (Array.isArray(state.simConfig.stormStops) && state.simConfig.stormStops.length > 0 ? normalizeStormStops(state.simConfig.stormStops) : null);
  const hourly = !stops && Array.isArray(state.activeSimHourlyRainMm) && state.activeSimHourlyRainMm.length > 0
    ? state.activeSimHourlyRainMm
    : null;
  let rects = '';
  if (stops && stops.length > 0) {
    const totalMin = Math.max(1, ...stops.map((s) => s.end_min));
    const maxRain = Math.max(10, ...stops.map((s) => s.rain_mm_hr));
    for (const s of stops) {
      if (s.rain_mm_hr <= 0) continue;
      const x = (s.start_min / totalMin) * W;
      const w = Math.max(1.5, ((s.end_min - s.start_min) / totalMin) * W);
      const h = Math.max(2, (s.rain_mm_hr / maxRain) * (H - 2));
      const y = H - h;
      rects += `<rect x="${x.toFixed(1)}" y="${y.toFixed(1)}" width="${w.toFixed(1)}" height="${h.toFixed(1)}" rx="1" fill="rgba(2,132,199,0.55)" />`;
    }
  } else if (hourly && hourly.length > 0) {
    const maxRain = Math.max(10, ...hourly.map((v) => Number(v) || 0));
    const bw = W / hourly.length;
    for (let i = 0; i < hourly.length; i++) {
      const v = Math.max(0, Number(hourly[i]) || 0);
      if (v <= 0) continue;
      const h = Math.max(2, (v / maxRain) * (H - 2));
      rects += `<rect x="${(i * bw).toFixed(1)}" y="${(H - h).toFixed(1)}" width="${Math.max(1, bw - 0.5).toFixed(1)}" height="${h.toFixed(1)}" fill="rgba(2,132,199,0.5)" />`;
    }
  }
  const nFrames = Math.max(1, state.frames.length);
  const frac = nFrames > 1 ? Math.min(1, Math.max(0, state.frameIdx / (nFrames - 1))) : 0;
  const px = (frac * W).toFixed(1);
  svg.innerHTML = `<rect x="0" y="${H - 1}" width="${W}" height="1" fill="rgba(148,163,184,0.35)" />${rects}<line x1="${px}" y1="0" x2="${px}" y2="${H}" stroke="var(--accent, #0284c7)" stroke-width="1.5" />`;
}

function getClockNowMs() {
  const qsNow = new URLSearchParams(window.location.search).get('as_of');
  if (qsNow) {
    const parsed = Date.parse(qsNow);
    if (Number.isFinite(parsed)) return parsed;
  }
  const replayIso = wxAnim?.meta?.replay_now_utc;
  if (replayIso) {
    const parsed = Date.parse(replayIso);
    if (Number.isFinite(parsed)) return parsed;
  }
  return Date.now();
}

function getForecastBarCalendarWindow() {
  if (state.spanHours < 24) return null;
  const nowMs = getClockNowMs();
  const baseMs = state.startEpochMs || nowMs;
  // Anchor D1 at 00:00:00 local time of today (in active display timezone).
  const p = getTimePartsInTz(nowMs);
  const elapsedTodayMs = (p.h24 * 3600 + p.mi * 60) * 1000 + (nowMs % 60_000);
  const d1MidnightMs = Math.round((nowMs - elapsedTodayMs) / 60_000) * 60_000;
  const numDays = 6; // D1..D6 (00:00 D1 through 23:59 D6 = 144 h)
  const barSpanMs = numDays * 86_400_000;
  const nowFrac = Math.min(1, Math.max(0, (nowMs - d1MidnightMs) / barSpanMs));
  return { d1MidnightMs, numDays, barSpanMs, nowMs, baseMs, nowFrac };
}

function renderForecastSegments() {
  const bar = $('forecast-bar');
  const tl = $('timeline');
  if (!bar || !tl) return;
  const useForecastBar = state.profile !== 'researcher' && state.spanHours > 0;
  document.body.classList.toggle('has-forecast-bar', useForecastBar);
  if (!useForecastBar) {
    bar.classList.add('hidden');
    tl.classList.remove('hidden');
    renderTimelineRainSparkline();
    return;
  }
  tl.classList.add('hidden');
  bar.classList.remove('hidden');
  const segEl = $('fb-segments');
  const startMs = state.startEpochMs;
  const spanMs = state.spanHours * 3600_000;
  const segs = [];
  const cal = getForecastBarCalendarWindow();
  const nowLine = $('fb-now-line');
  const pastShade = $('fb-past-shade');
  if (cal) {
    for (let i = 0; i < cal.numDays; i++) {
      // Sample midday of day i so DST/rounding never shifts the weekday label.
      const p = getTimePartsInTz(cal.d1MidnightMs + i * 86_400_000 + 43_200_000);
      segs.push(`<div class="fb-seg" data-seg="${i}" data-day="${p.dayKey}">${p.weekday} ${p.dayNum}</div>`);
    }
    const nowPct = `${(cal.nowFrac * 100).toFixed(2)}%`;
    if (nowLine) {
      nowLine.style.left = nowPct;
      nowLine.classList.remove('hidden');
    }
    if (pastShade) {
      pastShade.style.width = nowPct;
      pastShade.classList.remove('hidden');
    }
  } else {
    if (nowLine) nowLine.classList.add('hidden');
    if (pastShade) pastShade.classList.add('hidden');
    const slots = Math.max(4, Math.min(8, Math.round(state.spanHours / 3) || 4));
    for (let i = 0; i < slots; i++) {
      const p = getTimePartsInTz(startMs + (spanMs * i) / slots);
      const hh = String(p.h24).padStart(2, '0');
      const mi = String(p.mi).padStart(2, '0');
      segs.push(`<div class="fb-seg" data-seg="${i}">${hh}:${mi}</div>`);
    }
  }
  segEl.innerHTML = segs.join('');
}

function pointInGeom(lon, lat, geom) {
  if (!geom) return true;
  if (geom.type === 'Polygon' && Array.isArray(geom.coordinates?.[0])) {
    return pointInRing(lon, lat, geom.coordinates[0]);
  }
  if (geom.type === 'MultiPolygon' && Array.isArray(geom.coordinates)) {
    for (const poly of geom.coordinates) {
      if (Array.isArray(poly?.[0]) && pointInRing(lon, lat, poly[0])) return true;
    }
    return false;
  }
  return true;
}

function rebuildBoundaryCellMask() {
  if (!state.grid) { state.boundaryCellMask = null; return; }
  const meta = state.grid.metadata;
  const { cols, rows, active_mask } = meta;
  const [minLon, minLat, maxLon, maxLat] = meta.wgs84_bounds;
  const mask = new Uint8Array(cols * rows);
  for (let r = 0; r < rows; r++) {
    const lat = minLat + ((r + 0.5) / rows) * (maxLat - minLat);
    for (let c = 0; c < cols; c++) {
      const idx = r * cols + c;
      if (!active_mask[idx]) continue;
      const lon = minLon + ((c + 0.5) / cols) * (maxLon - minLon);
      if (!state.boundaryGeoJson || pointInGeom(lon, lat, state.boundaryGeoJson)) {
        mask[idx] = 1;
      }
    }
  }
  state.boundaryCellMask = mask;
}

function updateLiveMetrics() {
  const card = $('live-metrics');
  if (!card || !state.grid || !state.frames.length) return;
  const isPres = document.documentElement.dataset.presentation === 'true';
  const show = isPres ? true : Boolean(state.displayPrefs.showMetrics);
  card.classList.toggle('hidden', !show);
  if (!show) return;

  const cut = state.displayPrefs.depthCutoffM || 0.06;
  const idx = Math.min(state.frameIdx, state.frames.length - 1);
  const usePeakEnv = Boolean(state.envelopeMode && state.grid.envelope?.max_depth_m);
  if (!state.boundaryCellMask || state.boundaryCellMask.length !== state.grid.metadata.cols * state.grid.metadata.rows) {
    rebuildBoundaryCellMask();
  }
  const mask = state.boundaryCellMask;
  let totalCells = 0;
  let floodedCells = 0;
  let stagnantCells = 0;
  let sumDepth = 0;
  let peakDepth = 0;
  let stagnantKm2 = 0;
  let viewportLabel = null;

  // In Live mode, aggregate stats across all loaded basins in the current viewport (clipped to focused boundary if set)
  if (state.profile === 'public' && map && state.liveOverlays.size > 0) {
    const vb = map.getBounds();
    const vMinLon = vb.getWest();
    const vMaxLon = vb.getEast();
    const vMinLat = vb.getSouth();
    const vMaxLat = vb.getNorth();
    const hitStates = new Set();
    for (const [basinId, ov] of state.liveOverlays.entries()) {
      const m = ov.grid?.metadata;
      const e = ov.grid?.envelope;
      if (!m || !ov.frames?.length) continue;
      const [bMinLon, bMinLat, bMaxLon, bMaxLat] = m.wgs84_bounds;
      if (bMaxLon < vMinLon || bMinLon > vMaxLon || bMaxLat < vMinLat || bMinLat > vMaxLat) continue;
      const cols = m.cols;
      const rows = m.rows;
      const selfDxM = Number.isFinite(ov.dx_m) ? ov.dx_m : Number(m.dx_m);
      const fIdx = Math.min(state.frameIdx, ov.frames.length - 1);
      const dArr = (state.envelopeMode && e?.max_depth_m) ? e.max_depth_m : ov.frames[fIdx].depth;
      const aMask = m.active_mask;
      const cKm2 = (m.dx_m * m.dx_m) / 1_000_000;
      const finerBoxes = [];
      for (const ov2 of state.liveOverlays.values()) {
        const m2 = ov2.grid?.metadata;
        if (!m2 || !Array.isArray(m2.wgs84_bounds) || m2.wgs84_bounds.length !== 4) continue;
        const dx2 = Number.isFinite(ov2.dx_m) ? ov2.dx_m : Number(m2.dx_m);
        if (!Number.isFinite(dx2) || dx2 >= selfDxM) continue;
        if (!((ov2.tier === 'urban-2d' && selfDxM > 100) || (dx2 < selfDxM * 0.5))) continue;
        const [fW, fS, fE, fN] = m2.wgs84_bounds;
        if (!(fE < bMinLon || fW > bMaxLon || fN < bMinLat || fS > bMaxLat)) {
          finerBoxes.push(m2.wgs84_bounds);
        }
      }
      const hasFiner = finerBoxes.length > 0;
      let basinHits = 0;
      for (let r = 0; r < rows; r++) {
        const lat = bMinLat + ((r + 0.5) / rows) * (bMaxLat - bMinLat);
        if (lat < vMinLat || lat > vMaxLat) continue;
        for (let c = 0; c < cols; c++) {
          const lon = bMinLon + ((c + 0.5) / cols) * (bMaxLon - bMinLon);
          if (lon < vMinLon || lon > vMaxLon) continue;
          const cellIdx = r * cols + c;
          if (!aMask[cellIdx]) continue;
          if (hasFiner) {
            let covered = false;
            for (let fi = 0; fi < finerBoxes.length; fi++) {
              const fb = finerBoxes[fi];
              if (lon >= fb[0] && lon <= fb[2] && lat >= fb[1] && lat <= fb[3]) { covered = true; break; }
            }
            if (covered) continue;
          }
          if (state.boundaryGeoJson && !pointInGeom(lon, lat, state.boundaryGeoJson)) continue;
          basinHits++;
          totalCells++;
          const h = dArr[cellIdx];
          if (h > 0) sumDepth += h;
          if (h >= cut) {
            floodedCells++;
            stagnantCells++;
            stagnantKm2 += cKm2;
          }
          if (h > peakDepth) peakDepth = h;
        }
      }
      if (basinHits > 0) hitStates.add(formatStateName(basinId));
    }
    // If zoomed tighter than 1 grid cell, sample the enclosing cell at map center so stats never drop to 0
    if (totalCells === 0) {
      const ctr = map.getCenter();
      if (!state.boundaryGeoJson || pointInGeom(ctr.lng, ctr.lat, state.boundaryGeoJson)) {
        for (const [basinId, ov] of state.liveOverlays.entries()) {
          const m = ov.grid?.metadata;
          const e = ov.grid?.envelope;
          if (!m || !ov.frames?.length) continue;
          const selfDxM = Number.isFinite(ov.dx_m) ? ov.dx_m : Number(m.dx_m);
          if (isPointCoveredByFinerLiveBasin(ctr.lng, ctr.lat, selfDxM)) continue;
          const [bMinLon, bMinLat, bMaxLon, bMaxLat] = m.wgs84_bounds;
          if (ctr.lng < bMinLon || ctr.lng > bMaxLon || ctr.lat < bMinLat || ctr.lat > bMaxLat) continue;
          const c = Math.min(m.cols - 1, Math.max(0, Math.floor(((ctr.lng - bMinLon) / (bMaxLon - bMinLon)) * m.cols)));
          const r = Math.min(m.rows - 1, Math.max(0, Math.floor(((ctr.lat - bMinLat) / (bMaxLat - bMinLat)) * m.rows)));
          const cellIdx = r * m.cols + c;
          if (!m.active_mask[cellIdx]) continue;
          const fIdx = Math.min(state.frameIdx, ov.frames.length - 1);
          const dArr = (state.envelopeMode && e?.max_depth_m) ? e.max_depth_m : ov.frames[fIdx].depth;
          const h = dArr[cellIdx];
          totalCells = 1;
          sumDepth = h > 0 ? h : 0;
          peakDepth = h;
          if (h >= cut) {
            floodedCells = 1;
            stagnantCells = 1;
            stagnantKm2 = (m.dx_m * m.dx_m) / 1_000_000;
          }
          hitStates.add(formatStateName(basinId));
          break;
        }
      }
    }
    // Include active 30m FF1/compound cells in viewport so Area Flood Index reflects unified CF1 = F1 + FF1
    if (Array.isArray(overlayState.ff1Patches) && overlayState.ff1Patches.length && typeof getActiveFf1Frame === 'function') {
      const targetMs = typeof getCurrentFrameEpochMs === 'function' ? getCurrentFrameEpochMs() : getClockNowMs();
      const ffCut = Math.max(cut, 0.15);
      for (const p of overlayState.ff1Patches) {
        if (!state.envelopeMode && (targetMs < p.startMs - 1800_000 || targetMs > p.endMs + 36 * 3600_000)) continue;
        const [pMinLon, pMinLat, pMaxLon, pMaxLat] = p.bounds;
        if (pMaxLon < vMinLon || pMinLon > vMaxLon || pMaxLat < vMinLat || pMinLat > vMaxLat) continue;
        const fr = getActiveFf1Frame(p, targetMs);
        const d2 = fr.depth2cm;
        const sc = fr.scale;
        const cellKm2 = ((p.dxM || 30) * (p.dxM || 30)) / 1_000_000;
        const r0 = Math.max(0, Math.floor(((pMaxLat - Math.min(pMaxLat, vMaxLat)) / Math.max(1e-9, pMaxLat - pMinLat)) * p.rows));
        const r1 = Math.min(p.rows - 1, Math.ceil(((pMaxLat - Math.max(pMinLat, vMinLat)) / Math.max(1e-9, pMaxLat - pMinLat)) * p.rows));
        const c0 = Math.max(0, Math.floor(((Math.max(pMinLon, vMinLon) - pMinLon) / Math.max(1e-9, pMaxLon - pMinLon)) * p.cols));
        const c1 = Math.min(p.cols - 1, Math.ceil(((Math.min(pMaxLon, vMaxLon) - pMinLon) / Math.max(1e-9, pMaxLon - pMinLon)) * p.cols));
        for (let r = r0; r <= r1; r++) {
          const rowOff = r * p.cols;
          for (let c = c0; c <= c1; c++) {
            const h = d2[rowOff + c] * 0.02 * sc;
            if (h >= ffCut) {
              stagnantKm2 += cellKm2;
              if (h > peakDepth) peakDepth = h;
              if (floodedCells === 0) floodedCells = 1;
              if (totalCells === 0) totalCells = 100;
            }
          }
        }
      }
    }
    if (!state.boundaryGeoJson) {
      const statesArr = Array.from(hitStates);
      if (statesArr.length === 0) {
        viewportLabel = 'Current View';
      } else if (statesArr.length === 1) {
        viewportLabel = map.getZoom() >= 9.8 ? `Local View · ${statesArr[0]}` : statesArr[0];
      } else if (statesArr.length <= 2) {
        viewportLabel = statesArr.join(' & ');
      } else {
        viewportLabel = `Malaysia (${statesArr.length} catchments in view)`;
      }
    }
  } else {
    const meta = state.grid.metadata;
    const frame = state.frames[idx];
    const depth = usePeakEnv ? state.grid.envelope.max_depth_m : frame.depth;
    const [bMinLon, bMinLat, bMaxLon, bMaxLat] = meta.wgs84_bounds;
    const cols = meta.cols;
    const rows = meta.rows;
    // Intersect focused boundary with current map viewport so zooming in updates KPIs live
    const useViewportClip = state.profile === 'public' && Boolean(map);
    const vb = useViewportClip ? map.getBounds() : null;
    const vMinLon = vb ? vb.getWest() : -180;
    const vMaxLon = vb ? vb.getEast() : 180;
    const vMinLat = vb ? vb.getSouth() : -90;
    const vMaxLat = vb ? vb.getNorth() : 90;
    for (let r = 0; r < rows; r++) {
      const lat = bMinLat + ((r + 0.5) / rows) * (bMaxLat - bMinLat);
      if (useViewportClip && (lat < vMinLat || lat > vMaxLat)) continue;
      for (let c = 0; c < cols; c++) {
        const i = r * cols + c;
        if (!mask[i]) continue;
        if (useViewportClip) {
          const lon = bMinLon + ((c + 0.5) / cols) * (bMaxLon - bMinLon);
          if (lon < vMinLon || lon > vMaxLon) continue;
        }
        totalCells++;
        const h = depth[i];
        if (h > 0) sumDepth += h;
        if (h >= cut) {
          floodedCells++;
          stagnantCells++;
        }
        if (h > peakDepth) peakDepth = h;
      }
    }
    // If zoomed tighter than 1 grid cell inside focused boundary, sample the center cell
    if (totalCells === 0 && useViewportClip) {
      const ctr = map.getCenter();
      if (ctr.lng >= bMinLon && ctr.lng <= bMaxLon && ctr.lat >= bMinLat && ctr.lat <= bMaxLat) {
        const c = Math.min(cols - 1, Math.max(0, Math.floor(((ctr.lng - bMinLon) / (bMaxLon - bMinLon)) * cols)));
        const r = Math.min(rows - 1, Math.max(0, Math.floor(((ctr.lat - bMinLat) / (bMaxLat - bMinLat)) * rows)));
        const i = r * cols + c;
        if (mask[i]) {
          const h = depth[i];
          totalCells = 1;
          sumDepth = h > 0 ? h : 0;
          peakDepth = h;
          if (h >= cut) { floodedCells = 1; stagnantCells = 1; }
        }
      }
    }
    const cellKm2 = (meta.dx_m * meta.dx_m) / 1_000_000;
    stagnantKm2 = stagnantCells * cellKm2;
  }
  const avgDepth = totalCells > 0 ? sumDepth / totalCells : 0;
  const floodedPct = totalCells > 0 ? (floodedCells / totalCells) * 100 : 0;

  // Area-relative flood severity index in [0, 1] combining mean depth (0..0.45m) and flooded fraction
  const depthScore = Math.min(1, avgDepth / 0.45);
  const areaScore = Math.min(1, floodedPct / 85);
  const score = Math.min(1, depthScore * 0.65 + areaScore * 0.35);

  const badge = $('lm-badge');
  let lvl = 'low';
  let label = 'LOW';
  if (score >= 0.72) { lvl = 'danger'; label = 'DANGER'; }
  else if (score >= 0.46) { lvl = 'high'; label = 'HIGH'; }
  else if (score >= 0.22) { lvl = 'moderate'; label = 'MODERATE'; }
  badge.className = `lm-badge ${lvl}`;
  badge.textContent = label;
  if ($('mob-sum-dot')) $('mob-sum-dot').className = `mob-dot ${lvl}`;
  if ($('mob-sum-text')) {
    $('mob-sum-text').textContent = `${label} · ${fmtDepth(peakDepth, 2)} ▾`;
  }
  const trendEl = $('lm-trend');
  if (trendEl) {
    if (usePeakEnv) {
      trendEl.className = 'lm-trend';
      trendEl.textContent = 'Peak Max';
    } else if (idx === 0) {
      trendEl.className = 'lm-trend';
      trendEl.textContent = 'Current';
    } else {
      const lookback = Math.max(0, idx - 3);
      const prevDepth = state.frames[lookback].depth;
      let prevSum = 0;
      let prevFlooded = 0;
      for (let i = 0; i < prevDepth.length; i++) {
        if (!mask[i]) continue;
        if (prevDepth[i] > 0) prevSum += prevDepth[i];
        if (prevDepth[i] >= cut) prevFlooded++;
      }
      const prevAvg = totalCells > 0 ? prevSum / totalCells : 0;
      const prevPct = totalCells > 0 ? (prevFlooded / totalCells) * 100 : 0;
      const dAvg = avgDepth - prevAvg;
      const dPct = floodedPct - prevPct;
      if (dAvg > 0.0004 || dPct > 0.6) {
        trendEl.className = 'lm-trend rising';
        trendEl.textContent = 'Rising ▲';
      } else if (dAvg < -0.0004 || dPct < -0.6) {
        trendEl.className = 'lm-trend receding';
        trendEl.textContent = 'Receding ▼';
      } else {
        trendEl.className = 'lm-trend';
        trendEl.textContent = 'Steady ●';
      }
    }
  }
  $('lm-marker').style.left = `${(score * 100).toFixed(1)}%`;
  $('lm-avg').textContent = fmtDepth(avgDepth, 2);
  $('lm-peak').textContent = fmtDepth(peakDepth, 2);
  $('lm-pct').textContent = `${floodedPct.toFixed(0)}%`;
  const stagEl = $('lm-stagnant');
  if (stagEl) stagEl.textContent = fmtArea(stagnantKm2, 1);
  const rainEl = $('lm-rain');
  if (rainEl) rainEl.textContent = fmtRain(computeViewportAvgRainMmHr(), 1);
  if (state.profile === 'public' && !isPres && !state.directorOutlookSet) {
    const po = $('public-outlook');
    if (po) {
      const sel = $('preset-select');
      const presetName = sel && sel.selectedOptions[0] ? sel.selectedOptions[0].textContent : 'Local Flood Screening';
      const locName = viewportLabel || presetName;
      $('po-title').textContent = locName;
      const risk = $('po-risk');
      risk.className = `po-risk ${lvl}`;
      risk.textContent = label;
      const sc = state.simConfig;
      const hasLiveGrid = Boolean(state.spatialRainGrid) || state.activeEngine === 'Live · Cached';
      const modeDesc = hasLiveGrid
        ? 'live NWP regional forecast'
        : (sc.mode === 'stress'
          ? `hypothetical ${sc.stressMmDay} mm/day × ${sc.stressDays}d stress-test`
          : `hypothetical ${fmtRain(sc.rainfallMmHr * (sc.rainMult || 1), 0)} scenario — not live forecast`);
      const actionHint = peakDepth >= 0.30
        ? ' >30 cm: move vehicles and do not drive through floodwater.'
        : peakDepth >= 0.15
          ? ' 15–30 cm: move parked cars from low streets.'
          : ' Click any spot on the map to check your floor height.';
      $('po-summary').textContent =
        `Peak depth ${fmtDepth(peakDepth, 2)} across ${floodedPct.toFixed(0)}% of area (${modeDesc}).${actionHint}`;
      $('po-hotspots').innerHTML = '';
      if (state.serverConfig?.disclaimer) {
        const staleTag = state.serverContext?.is_stale ? ' [Feed stale >12h]' : '';
        $('po-foot').textContent = `${state.serverConfig.disclaimer}${staleTag}`;
      }
      po.classList.remove('hidden');
    }
  }
  updateLiveHotspots(idx);
}

function sampleLocalPeakDepth(frame, lat, lon) {
  if (!state.grid || !frame) return 0;
  const hit = lngLatToCell(lon, lat);
  if (!hit) return 0;
  const { cols, rows, active_mask } = state.grid.metadata;
  let best = 0;
  for (let dr = -1; dr <= 1; dr++) {
    for (let dc = -1; dc <= 1; dc++) {
      const r = hit.row + dr;
      const c = hit.col + dc;
      if (r < 0 || c < 0 || r >= rows || c >= cols) continue;
      const i = r * cols + c;
      if (active_mask[i] && frame.depth[i] > best) best = frame.depth[i];
    }
  }
  return best;
}

function updateLiveHotspots(frameIdx) {
  const spots = state.outlookHotspots;
  if (!Array.isArray(spots) || spots.length === 0 || !state.frames.length) return;
  const f0 = state.frames[0];
  const fCur = state.frames[Math.min(frameIdx, state.frames.length - 1)];
  const frac = state.frames.length > 1 ? frameIdx / (state.frames.length - 1) : 0;

  const pinFeatures = [];
  const rowsHtml = spots.map((s) => {
    let statusText = s.status || '';
    let tone = s.tone || '';

    if (Number.isFinite(s.lat) && Number.isFinite(s.lon)) {
      const h0 = sampleLocalPeakDepth(f0, s.lat, s.lon);
      const hCur = sampleLocalPeakDepth(fCur, s.lat, s.lon);
      let tideIcon = 'arus-tide-steady-normal';
      if (s.kind === 'tide' && state.hourlyTideM && state.hourlyTideM.length > 0) {
        const tIdx = Math.min(state.hourlyTideM.length - 1, Math.floor(frac * state.hourlyTideM.length));
        const prevIdx = Math.max(0, tIdx - 2);
        const tideM = state.hourlyTideM[tIdx];
        const delta = tideM - state.hourlyTideM[prevIdx];
        const trend = delta > 0.04 ? 'up' : delta < -0.04 ? 'down' : 'steady';
        const level = tideM >= 1.85 ? 'high' : 'normal';
        tideIcon = `arus-tide-${trend}-${level}`;
        const sign = tideM >= 0 ? '+' : '';
        const arrow = trend === 'up' ? '▲' : trend === 'down' ? '▼' : '–';
        const tag = tideM >= 1.85 ? `High ${arrow}` : trend === 'up' ? `Rising ${arrow}` : trend === 'down' ? `Falling ${arrow}` : `Steady ${arrow}`;
        tone = tideM >= 1.85 ? 'warn' : '';
        statusText = `${sign}${tideM.toFixed(2)} m · ${tag}`;
      } else if (Number.isFinite(s.base_stage_m)) {
        const liveStage = s.base_stage_m + (hCur - h0);
        if (Number.isFinite(s.alert_m)) {
          const diff = liveStage - s.alert_m;
          if (diff >= 0) {
            tone = 'danger';
            statusText = `${liveStage.toFixed(2)} m · ABOVE ALERT`;
          } else if (diff >= -0.4) {
            tone = 'warn';
            statusText = `${liveStage.toFixed(2)} m · ${diff.toFixed(2)} m Alert`;
          } else {
            tone = hCur >= 0.12 ? 'warn' : '';
            statusText = `${liveStage.toFixed(2)} m · ${hCur.toFixed(2)} m depth`;
          }
        } else {
          tone = hCur >= 0.35 ? 'danger' : hCur >= 0.12 ? 'warn' : '';
          statusText = `${liveStage.toFixed(2)} m · ${hCur.toFixed(2)} m`;
        }
      } else {
        const cut = state.displayPrefs.depthCutoffM || 0.06;
        tone = hCur >= 0.35 ? 'danger' : hCur >= cut ? 'warn' : '';
        statusText = hCur >= cut ? `~${hCur.toFixed(1)} m est.` : `Dry (<${Math.round(cut * 100)} cm)`;
      }

      pinFeatures.push({
        type: 'Feature',
        geometry: { type: 'Point', coordinates: [s.lon, s.lat] },
        properties: {
          name: s.name || '',
          kind: s.kind || 'gauge',
          icon: tideIcon,
          color: tone === 'danger' ? '#e11d48' : tone === 'warn' ? '#d97706' : '#0284c7',
        },
      });
    }

    const cls = tone ? ` ${tone}` : '';
    return `<div class="po-spot"><span class="po-spot-name">${s.name}</span><span class="po-spot-val${cls}">${statusText}</span></div>`;
  }).join('');

  $('po-hotspots').innerHTML = rowsHtml;
  if (map && map.getSource('arus-hotspots') && pinFeatures.length > 0) {
    map.getSource('arus-hotspots').setData({ type: 'FeatureCollection', features: pinFeatures });
  }
}

function fmtMytDisplay(epochMs, includeYear = true) {
  const tz = getActiveTimeZone();
  const p = getTimePartsInTz(epochMs, tz);
  const d = new Date(epochMs);
  let datePart;
  try {
    datePart = d.toLocaleDateString('en-GB', {
      day: '2-digit',
      month: 'short',
      ...(includeYear ? { year: 'numeric' } : {}),
      timeZone: tz,
    });
  } catch (_) {
    datePart = `${p.day} ${p.month}${includeYear ? ` ${p.year}` : ''}`;
  }
  const timePart = state.displayPrefs.clock === '24h'
    ? `${String(p.h24).padStart(2, '0')}:${String(p.mi).padStart(2, '0')}`
    : `${p.h24 % 12 || 12}:${String(p.mi).padStart(2, '0')} ${p.h24 >= 12 ? 'PM' : 'AM'}`;
  return `${datePart}, ${timePart} ${p.tzShort}`;
}

function fmtMytSlug(epochMs) {
  const d = new Date(epochMs);
  const parts = new Intl.DateTimeFormat('en-GB', {
    year: 'numeric', month: '2-digit', day: '2-digit',
    hour: '2-digit', minute: '2-digit', hour12: false,
    timeZone: 'Asia/Kuala_Lumpur',
  }).formatToParts(d);
  const get = (t) => parts.find((p) => p.type === t)?.value || '00';
  return `${get('year')}${get('month')}${get('day')}-${get('hour')}${get('minute')}myt`;
}

function fmtDurationHM(totalMinutes) {
  const mins = Math.max(0, Math.round(Number(totalMinutes) || 0));
  const hh = Math.floor(mins / 60);
  const mm = mins % 60;
  return `${String(hh).padStart(2, '0')}:${String(mm).padStart(2, '0')}`;
}

function getCurrentFrameEpochMs() {
  const idx = Math.min(state.frameIdx, Math.max(0, state.frames.length - 1));
  const cur = state.frames[idx]?.time_s || 0;
  const tot = Math.max(1, state.frames[state.frames.length - 1]?.time_s || 1);
  const rawBaseMs = state.startEpochMs
    || (state.serverContext?.context?.cycle_iso ? Date.parse(state.serverContext.context.cycle_iso) : Date.now());
  if (state.spanHours > 0) {
    if (state.profile !== 'researcher' && Number.isFinite(state.forecastHour)) {
      const baseSnap15Ms = Math.floor(rawBaseMs / 900_000) * 900_000;
      return baseSnap15Ms + state.forecastHour * 3600_000;
    }
    return rawBaseMs + (cur / tot) * state.spanHours * 3600_000;
  }
  return rawBaseMs + cur * 1000;
}

function fmtEnvelopeRangeDisplay(includeYear = true) {
  const tz = getActiveTimeZone();
  if (state.spanHours > 0) {
    const startMs = state.startEpochMs;
    const endMs = state.startEpochMs + state.spanHours * 3600_000;
    const pEnd = getTimePartsInTz(endMs, tz);
    try {
      const fmtStart = new Date(startMs).toLocaleDateString('en-GB', {
        day: '2-digit',
        month: 'short',
        timeZone: tz,
      });
      const fmtEnd = new Date(endMs).toLocaleDateString('en-GB', {
        day: '2-digit',
        month: 'short',
        ...(includeYear ? { year: 'numeric' } : {}),
        timeZone: tz,
      });
      return `Peak Max · ${fmtStart} – ${fmtEnd} ${pEnd.tzShort}`;
    } catch (_) {
      return `Peak Max · ${Math.round(state.spanHours / 24)}d ${pEnd.tzShort}`;
    }
  }
  const tot = state.frames.length ? (state.frames[state.frames.length - 1].time_s || 0) : 0;
  return `Peak Max · 00:00 – ${fmtMMSS(tot)}`;
}

function updateTimeReadout() {
  if (!state.frames.length) return;
  const idx = Math.min(state.frameIdx, state.frames.length - 1);
  const cur = state.frames[idx].time_s;
  const tot = state.frames[state.frames.length - 1].time_s || 0;
  const frameMs = getCurrentFrameEpochMs();
  if (state.envelopeMode) {
    $('time-readout').textContent = fmtEnvelopeRangeDisplay(false);
  } else if (state.profile === 'researcher') {
    const totalMin = Array.isArray(state.activeStormStops) && state.activeStormStops.length > 0
      ? Math.max(1, ...state.activeStormStops.map((s) => s.end_min))
      : (state.spanHours > 0 ? state.spanHours * 60 : Math.max(1, tot / 60));
    const elapsedMin = tot > 0 ? (cur / tot) * totalMin : 0;
    const elapsedStr = `+${fmtDurationHM(elapsedMin)} / ${fmtDurationHM(totalMin)}`;
    if (window.innerWidth <= 520) {
      $('time-readout').textContent = elapsedStr;
    } else {
      const p = getTimePartsInTz(frameMs);
      const clockStr = state.displayPrefs.clock === '24h'
        ? `${String(p.h24).padStart(2, '0')}:${String(p.mi).padStart(2, '0')}`
        : `${p.h24 % 12 || 12}:${String(p.mi).padStart(2, '0')} ${p.h24 >= 12 ? 'PM' : 'AM'}`;
      $('time-readout').textContent = `${clockStr} · ${elapsedStr}`;
    }
  } else if (state.spanHours > 0) {
    $('time-readout').textContent = fmtMytDisplay(frameMs, false);
  } else {
    $('time-readout').textContent = `${fmtMytDisplay(frameMs, false)} · ${fmtMMSS(cur)} / ${fmtMMSS(tot)}`;
  }
  renderTimelineRainSparkline();

  if (state.spanHours > 0) {
    const cal = getForecastBarCalendarWindow();
    const epochMs = frameMs;
    const frac = cal
      ? Math.min(1, Math.max(0, (epochMs - cal.d1MidnightMs) / cal.barSpanMs))
      : (Number.isFinite(state.forecastHour)
        ? Math.min(1, Math.max(0, state.forecastHour / state.spanHours))
        : (state.frames.length > 1 ? idx / (state.frames.length - 1) : 0));
    const pct = frac * 100;
    $('fb-fill').style.width = `${pct.toFixed(2)}%`;
    const callout = $('fb-callout');
    const isPastObs = cal && epochMs < cal.nowMs - 1800_000;
    callout.textContent = state.envelopeMode
      ? fmtEnvelopeRangeDisplay(false)
      : (isPastObs ? `Obs · ${fmtCalloutTime(epochMs)}` : fmtCalloutTime(epochMs));
    callout.style.left = state.envelopeMode ? '50%' : `${Math.max(12, Math.min(88, pct)).toFixed(2)}%`;
    if (cal) {
      const nowPct = `${(cal.nowFrac * 100).toFixed(2)}%`;
      if ($('fb-now-line')) $('fb-now-line').style.left = nowPct;
      if ($('fb-past-shade')) $('fb-past-shade').style.width = nowPct;
    }
    const segNodes = document.querySelectorAll('#fb-segments .fb-seg');
    if (segNodes.length > 0) {
      let activeIdx;
      if (state.spanHours >= 24) {
        const curDayKey = getTimePartsInTz(epochMs).dayKey;
        let matched = -1;
        segNodes.forEach((n, i) => {
          if (n.dataset.day === curDayKey) matched = i;
        });
        activeIdx = matched >= 0
          ? matched
          : Math.min(segNodes.length - 1, Math.floor(frac * segNodes.length));
      } else {
        activeIdx = Math.min(segNodes.length - 1, Math.floor(frac * segNodes.length));
      }
      segNodes.forEach((n, i) => n.classList.toggle('active', i === activeIdx));
    }
  }
  updateFrameTelemetry();
  updateLiveMetrics();
  if (state.verdictTarget) renderSiteVerdict(true);
}

function updateInterventionBar() {
  const count = state.interventions.length;
  const dx = state.grid?.metadata?.dx_m || 30;
  const cellArea = dx * dx;
  let fillM3 = 0;
  let cutM3 = 0;
  for (const iv of state.interventions) {
    if (iv.delta_m > 0) fillM3 += iv.delta_m * cellArea;
    else if (iv.delta_m < 0) cutM3 += Math.abs(iv.delta_m) * cellArea;
  }
  const volParts = [];
  if (fillM3 > 0) volParts.push(`+${Math.round(fillM3).toLocaleString()} m³ fill`);
  if (cutM3 > 0) volParts.push(`-${Math.round(cutM3).toLocaleString()} m³ cut`);
  $('iv-count').textContent = volParts.length ? `${count} cells (${volParts.join(', ')})` : `${count} cells`;
  $('intervention-bar').classList.toggle('hidden', count === 0);
  $('btn-compare').classList.toggle('hidden', count === 0);
  $('btn-compare').disabled = count === 0;
  renderScenarioObjects();
}

function rebuildInterventionsFromStrokes() {
  const flat = [];
  for (const s of (state.interventionStrokes || [])) {
    if (Array.isArray(s.cells)) {
      for (const c of s.cells) flat.push({ ...c });
    }
  }
  state.interventions = flat;
}

function renderScenarioObjects() {
  const wrap = $('scenario-objects-wrap');
  const list = $('scenario-objects-list');
  const cntEl = $('scenario-objects-count');
  if (!wrap || !list) return;
  const strokes = Array.isArray(state.interventionStrokes) ? state.interventionStrokes : [];
  const pins = Array.isArray(state.observedGauges) ? state.observedGauges : [];
  const total = strokes.length + pins.length;
  if (cntEl) cntEl.textContent = String(total);
  wrap.classList.toggle('hidden', total === 0);
  if (total === 0) {
    list.innerHTML = '';
    return;
  }
  const rows = [];
  strokes.forEach((s, idx) => {
    const cls = s.kind === 'pond' ? 'pond' : 'bund';
    rows.push(
      `<div class="scenario-obj-row"><span class="scenario-obj-label"><span class="scenario-obj-badge ${cls}"></span>${s.label}</span><button type="button" class="btn btn-xs" data-rm-stroke="${idx}" aria-label="Remove object">×</button></div>`
    );
  });
  pins.forEach((p, idx) => {
    const lbl = `Pin ${fmtDepth(Number(p.depth_m) || 0.5, 1)} (${Number(p.lat).toFixed(3)}, ${Number(p.lon).toFixed(3)})`;
    rows.push(
      `<div class="scenario-obj-row"><span class="scenario-obj-label"><span class="scenario-obj-badge pin"></span>${lbl}</span><button type="button" class="btn btn-xs" data-rm-pin="${idx}" aria-label="Remove flood pin">×</button></div>`
    );
  });
  list.innerHTML = rows.join('');
  list.querySelectorAll('[data-rm-stroke]').forEach((btn) => {
    btn.addEventListener('click', () => {
      const idx = parseInt(btn.dataset.rmStroke, 10);
      if (!Number.isFinite(idx) || idx < 0 || idx >= state.interventionStrokes.length) return;
      state.interventionStrokes.splice(idx, 1);
      rebuildInterventionsFromStrokes();
      state.lastBundCell = null;
      state.staticVectorsDirty = true;
      updateInterventionBar();
      renderFloodCanvas(true);
    });
  });
  list.querySelectorAll('[data-rm-pin]').forEach((btn) => {
    btn.addEventListener('click', () => {
      const idx = parseInt(btn.dataset.rmPin, 10);
      if (!Number.isFinite(idx) || idx < 0 || idx >= state.observedGauges.length) return;
      state.observedGauges.splice(idx, 1);
      state.staticVectorsDirty = true;
      updateFloodPinBar();
      updateFloodPinsLayer();
      renderScenarioObjects();
    });
  });
}

function getActiveToolHudSpec(tool) {
  if (!tool) return null;
  if (tool === 'pick') {
    return { title: 'Pick Basin', hint: 'Click anywhere on the map to recenter domain' };
  }
  if (tool === 'floodpin') {
    return { title: 'Flood Pin', hint: 'Click inside dashed domain to place · Esc to exit' };
  }
  if (tool === 'bund') {
    const h = parseFloat($('bund-height')?.value || '2.0') || 2.0;
    return { title: `Bund Line (+${h.toFixed(1)} m)`, hint: 'Draw inside dashed domain · Esc to exit' };
  }
  if (tool === 'pond') {
    return { title: 'Pond (−0.8 m)', hint: 'Click inside dashed domain to excavate · Esc to exit' };
  }
  if (tool === 'inspect') {
    return { title: 'Inspect Cell', hint: 'Click any cell on the map to plot hydrograph · Esc to exit' };
  }
  if (tool === 'xsection') {
    return { title: 'Profile A–B', hint: 'Click Point A then Point B on the map · Esc to exit' };
  }
  return null;
}

function updateToolHud() {
  const hud = $('tool-hud');
  const spec = state.profile === 'researcher' ? getActiveToolHudSpec(state.tool) : null;
  if (hud) {
    if (spec) {
      if ($('tool-hud-title')) $('tool-hud-title').textContent = spec.title;
      if ($('tool-hud-hint')) $('tool-hud-hint').textContent = spec.hint;
      hud.classList.remove('hidden');
    } else {
      hud.classList.add('hidden');
    }
  }
  if (map) {
    const canvas = map.getCanvas();
    if (canvas) {
      if (spec) {
        canvas.style.cursor = 'crosshair';
      } else if (!state.pickingStressSite && !state.pinDropMode) {
        canvas.style.cursor = '';
      }
    }
  }
}

function syncDiffLayerVisibility() {
  const hasDiff = Boolean(state.diffData && state.diffData.delta_max_depth_m);
  document.querySelectorAll('[data-layer="diff"]').forEach((el) => {
    el.classList.toggle('hidden', !hasDiff);
  });
  if (!hasDiff && state.layer === 'diff') {
    state.layer = 'depth';
    document.querySelectorAll('[data-layer]').forEach((el) => {
      el.classList.toggle('active', el.dataset.layer === 'depth');
    });
  }
}

function setTool(tool) {
  const next = tool || null;
  state.tool = next;
  if (next === 'pick' && map) {
    map.setMaxBounds(null);
  }
  document.querySelectorAll('[data-tool]').forEach((el) => {
    el.classList.toggle('active', Boolean(next) && el.dataset.tool === next);
  });
  updateFloodPinBar();
  updateToolHud();
  if (map && layersReady && map.getLayer('arus-domain-outline')) {
    const isPres = document.documentElement.dataset.presentation === 'true';
    const showBox = !isPres && !state.boundaryGeoJson && ['pick', 'floodpin', 'bund', 'pond'].includes(next);
    map.setLayoutProperty('arus-domain-outline', 'visibility', showBox ? 'visible' : 'none');
  }
}

function setLayer(layer) {
  syncDiffLayerVisibility();
  if (layer === 'diff' && !state.diffData) layer = 'depth';
  if (!['depth', 'velocity', 'hazard', 'arrival', 'diff'].includes(layer)) layer = 'depth';
  if (!isLayerAvailable(layer)) layer = 'depth';
  state.layer = layer;
  document.querySelectorAll('[data-layer]').forEach((el) => {
    el.classList.toggle('active', el.dataset.layer === layer);
  });
  const bar = $('legend-bar');
  const ticks = $('legend-ticks');
  const note = $('legend-note');
  const cut = state.displayPrefs.depthCutoffM || 0.06;
  if (layer === 'depth') {
    bar.style.background = 'linear-gradient(90deg, #67e8f9 0%, #06b6d4 20%, #2563eb 40%, #6338ee 60%, #521ca4 80%, #290748 100%)';
    ticks.innerHTML = `<span>${fmtDepth(cut, 2)}</span><span>${fmtDepth(0.5, 1)}</span><span>${fmtDepth(1.2, 1)}</span><span>${fmtDepth(2.5, 1)}+</span>`;
    note.textContent = `Flood depth above ground. Depths below ${Math.round(cut * 100)} cm hidden.`;
  } else if (layer === 'velocity') {
    bar.style.background = 'linear-gradient(90deg, #2dd4bf, #0284c7, #4f46e5)';
    ticks.innerHTML = `<span>${fmtSpeed(0.0, 1)}</span><span>${fmtSpeed(0.7, 1)}</span><span>${fmtSpeed(1.4, 1)}+</span>`;
    note.textContent = 'Depth-averaged velocity |v| with streamlines.';
  } else if (layer === 'hazard') {
    bar.style.background = 'linear-gradient(90deg, #38bdf8 0% 25%, #facc15 25% 50%, #f97316 50% 75%, #e11d48 75% 100%)';
    ticks.innerHTML = '<span>Low</span><span>Mod</span><span>Ext</span>';
    note.textContent = state.profile === 'public'
      ? 'Flood danger level (combines water depth and flow speed).'
      : 'DEFRA FD2320 hazard rating: h × (v + 0.5).';
  } else if (layer === 'arrival') {
    bar.style.background = 'linear-gradient(90deg, #e11d48, #f97316, #facc15, #38bdf8)';
    ticks.innerHTML = '<span>Early</span><span>Mid</span><span>Late</span>';
    note.textContent = 'Flood arrival time (onset ETA from storm start).';
  } else {
    bar.style.background = 'linear-gradient(90deg, #0d9488, #cbd5e1 50%, #e11d48)';
    ticks.innerHTML = `<span>−${fmtDepth(0.3, 1)} Lower</span><span>0</span><span>+${fmtDepth(0.3, 1)} Higher</span>`;
    note.textContent = 'Max depth change: Breached/Edited minus Baseline.';
  }
  webglFlood.setMode(layer);
  renderFloodCanvas(true);
}

function findNearestFrameIdxByHour(frames, forecastHour) {
  if (!Array.isArray(frames) || !frames.length) return 0;
  const targetS = (Number(forecastHour) || 0) * 3600;
  let bestIdx = 0;
  let bestDiff = Math.abs((frames[0]?.time_s || 0) - targetS);
  for (let i = 1; i < frames.length; i++) {
    const diff = Math.abs((frames[i]?.time_s || 0) - targetS);
    if (diff < bestDiff) {
      bestDiff = diff;
      bestIdx = i;
    }
  }
  return bestIdx;
}

function animationLoop(now) {
  const canStep = state.frames.length > 1 || (state.profile !== 'researcher' && state.spanHours > 0);
  if (state.playing && canStep && now - state.lastTickMs > (220 / state.speed)) {
    if (state.profile !== 'researcher' && state.spanHours > 0) {
      const minFrameHr = state.frames.length ? Math.round((state.frames[0]?.time_s || 0) / 3600) : 0;
      const curHr = Number.isFinite(state.forecastHour) ? state.forecastHour : 0;
      const nextHr = curHr >= state.spanHours ? minFrameHr : curHr + 1;
      state.forecastHour = nextHr;
      state.frameIdx = findNearestFrameIdxByHour(state.frames, state.forecastHour);
    } else {
      state.forecastHour = null;
      state.frameIdx = (state.frameIdx + 1) % state.frames.length;
    }
    $('scrubber').value = String(state.frameIdx);
    updateTimeReadout();
    if (state.xsecPts.length === 2) renderCrossSectionInspector();
    else if (state.selectedCell) renderHydrographInspector();
    state.lastTickMs = now;
    renderFloodCanvas(true);
  }
  requestAnimationFrame(animationLoop);
}

async function fetchLiveMultiModelNwp() {
  const btn = $('btn-nwp');
  const card = $('nwp-card');
  const badge = $('nwp-agree');
  const rows = $('nwp-rows');
  btn.disabled = true;
  btn.textContent = 'Fetching…';
  try {
    const { lat, lon } = state.center;
    const url = `https://api.open-meteo.com/v1/forecast?latitude=${lat.toFixed(4)}&longitude=${lon.toFixed(4)}&models=ecmwf_ifs025,gfs_global,icon_seamless&hourly=precipitation,soil_moisture_0_to_7cm&past_days=2&forecast_days=5&timezone=GMT`;
    const resp = await fetch(url);
    if (!resp.ok) throw new Error(`HTTP ${resp.status}`);
    const data = await resp.json();
    const h = data.hourly || {};
    const models = [
      { id: 'ecmwf_ifs025', label: 'ECMWF' },
      { id: 'gfs_global', label: 'GFS' },
      { id: 'icon_seamless', label: 'ICON' },
    ];
    const stats = models.map((m) => {
      const arr = (h[`precipitation_${m.id}`] || []).slice(48);
      const total = arr.reduce((acc, v) => acc + (typeof v === 'number' ? v : 0), 0);
      let peak24 = 0;
      for (let i = 0; i + 24 <= arr.length; i++) {
        let s = 0;
        for (let j = i; j < i + 24; j++) s += typeof arr[j] === 'number' ? arr[j] : 0;
        if (s > peak24) peak24 = s;
      }
      const peakHr = arr.reduce((mx, v) => (typeof v === 'number' && v > mx ? v : mx), 0);
      const smArr = h[`soil_moisture_0_to_7cm_${m.id}`] || [];
      let latestSm = null;
      for (let i = Math.min(48, smArr.length - 1); i >= 0; i--) {
        if (typeof smArr[i] === 'number') { latestSm = smArr[i]; break; }
      }
      return { ...m, total, peak24, peakHr, latestSm };
    });

    const peaks = stats.map((s) => s.peak24);
    const maxP = Math.max(...peaks);
    const minP = Math.min(...peaks);
    const spread = maxP - minP;
    const ratio = maxP > 1e-6 ? spread / maxP : 0;
    const level = ratio >= 0.5 && spread >= 25 ? 'low' : ratio >= 0.25 && spread >= 10 ? 'moderate' : 'high';
    state.nwpPeakMmHr = Math.max(...stats.map((s) => s.peakHr));

    badge.className = `nwp-badge ${level}`;
    badge.textContent = `${level[0].toUpperCase()}${level.slice(1)} agreement`;
    rows.innerHTML = stats.map((s) => {
      const smTxt = s.latestSm !== null ? ` · SM ${s.latestSm.toFixed(2)}` : '';
      return `<div class="nwp-row"><span>${s.label}${smTxt}</span><strong>${s.total.toFixed(0)}mm (24h ${s.peak24.toFixed(0)})</strong></div>`;
    }).join('');
    card.classList.remove('hidden');
  } catch (err) {
    badge.className = 'nwp-badge low';
    badge.textContent = 'Offline / Error';
    rows.innerHTML = `<div class="nwp-row"><span>${String(err.message).slice(0, 36)}</span></div>`;
    card.classList.remove('hidden');
  } finally {
    btn.disabled = false;
    btn.textContent = 'Fetch Live';
  }
}

async function openSourcesModal() {
  $('sources-modal').classList.remove('hidden');
  const grid = $('sources-grid');
  grid.textContent = 'Loading catalog…';
  const fmtTag = (t) => String(t || '').replace(/_/g, ' ').replace(/\b\w/g, (c) => c.toUpperCase());
  const safeHref = (u) => {
    try {
      const parsed = new URL(String(u));
      return (parsed.protocol === 'https:' || parsed.protocol === 'http:') ? parsed.href : null;
    } catch (_) { return null; }
  };
  try {
    const resp = await fetch(apiUrl('api/v1/catalog/sources'));
    if (!resp.ok) throw new Error('Catalog not configured');
    const data = await resp.json();
    grid.textContent = '';
    const ctx = state.serverContext?.context;
    if (ctx) {
      const banner = document.createElement('div');
      banner.className = 'src-card';
      banner.style.cssText = 'grid-column:1/-1;border-color:var(--accent);background:var(--hud-well)';
      const bTitle = document.createElement('strong');
      const basinTitle = String(ctx.basin_id || '').replace(/(^|[-_])\w/g, (m) => m.toUpperCase()).replace(/[-_]/g, ' ');
      bTitle.textContent = `Active Live Run · Basin: ${basinTitle}${state.serverContext.is_stale ? ' (STALE >12h)' : ''}`;
      const bSub = document.createElement('div');
      bSub.style.color = 'var(--ink-2)';
      bSub.textContent = `Forecast cycle: ${fmtMytDisplay(Date.parse(ctx.cycle_iso), true)} · Terrain: Terrarium 30m DEM`;
      banner.append(bTitle, bSub);
      grid.appendChild(banner);
    }
    for (const s of (data.sources || [])) {
      const card = document.createElement('div');
      card.className = 'src-card';
      const title = document.createElement('strong');
      title.textContent = s.title || s.id || 'Source';
      const badges = document.createElement('div');
      const b1 = document.createElement('span');
      b1.className = `src-badge ${s.access === 'public' ? 'pub' : ''}`;
      b1.textContent = fmtTag(s.access);
      const b2 = document.createElement('span');
      b2.className = 'src-badge';
      b2.textContent = fmtTag(s.data_class);
      badges.append(b1, document.createTextNode(' '), b2);
      if (s.license?.noncommercial_only) {
        const b3 = document.createElement('span');
        b3.className = 'src-badge';
        b3.textContent = 'Noncommercial';
        badges.append(document.createTextNode(' '), b3);
      }
      const meta = document.createElement('div');
      meta.style.color = 'var(--ink-3)';
      meta.textContent = `${s.provider || ''} · ${s.license?.name || ''}`;
      card.append(title, badges, meta);
      const docUrl = safeHref(s.documentation_urls?.[0]);
      if (docUrl) {
        const link = document.createElement('a');
        link.href = docUrl;
        link.target = '_blank';
        link.rel = 'noopener noreferrer';
        link.style.cssText = 'font-size:11px;color:var(--accent);text-decoration:none;margin-top:2px;display:inline-block';
        link.textContent = 'Official docs ↗';
        card.appendChild(link);
      }
      grid.appendChild(card);
    }
  } catch (e) {
    grid.textContent = String(e.message || e);
  }
}

function setCustomPresetLabel(label) {
  const sel = $('preset-select');
  if (!sel) return;
  const clean = String(label || '').replace(/^★\s*/, '').trim();
  const matched = PRESETS.find((p) => p.name.toLowerCase() === clean.toLowerCase());
  if (matched) {
    sel.querySelector('option[value="__custom"]')?.remove();
    sel.value = matched.id;
    return;
  }
  let opt = sel.querySelector('option[value="__custom"]');
  if (!opt) {
    opt = document.createElement('option');
    opt.value = '__custom';
    sel.insertBefore(opt, sel.firstChild);
  }
  opt.textContent = clean;
  sel.value = '__custom';
}

function wireUi() {
  const sel = $('preset-select');
  sel.innerHTML = PRESETS.map((p) => `<option value="${p.id}">${p.name}</option>`).join('');
  sel.addEventListener('change', async () => {
    const p = PRESETS.find((x) => x.id === sel.value);
    if (!p) return;
    if ($('coord-search')) $('coord-search').value = '';
    clearLivePin();
    state.uploadedDem = null;
    state.cachedDem = null;
    state.interventions = [];
    updateInterventionBar();
    if (p.boundaryQuery) {
      await loadBoundaryByQuery(p.boundaryQuery, { runSim: false });
      if (p.liveBasin && await tryLoadPrecomputedLive(p.liveBasin)) return;
      if (state.profile !== 'researcher') await runSimulation(false);
      return;
    }
    clearBoundaryFocus();
    state.center = { lon: p.lon, lat: p.lat };
    map.flyTo({
      center: [p.lon, p.lat],
      zoom: p.zoom,
      pitch: Number.isFinite(p.pitch) ? p.pitch : 0,
      bearing: Number.isFinite(p.bearing) ? p.bearing : 0,
      duration: 900,
    });
    if (p.liveBasin && await tryLoadPrecomputedLive(p.liveBasin)) return;
    if (state.profile !== 'researcher') runSimulation(false);
  });

  $('btn-save-default')?.addEventListener('click', () => {
    if (!map) return;
    const c = map.getCenter();
    const z = map.getZoom();
    const label = $('coord-search')?.value?.trim()
      || $('preset-select')?.selectedOptions?.[0]?.textContent?.trim()
      || `${c.lat.toFixed(4)}, ${c.lng.toFixed(4)}`;
    saveUserPrefs({
      last_center: { lat: Number(c.lat.toFixed(5)), lon: Number(c.lng.toFixed(5)), zoom: Number(z.toFixed(2)), label },
    });
    showToast(`Saved "${label}" as your personal default view.`);
  });

  const searchInput = $('coord-search');
  const searchDropdown = $('search-results');
  let searchTimer = null;
  let searchSeq = 0;
  let searchHits = [];
  let searchActiveIdx = -1;

  const hideSearchDropdown = () => {
    if (searchDropdown) searchDropdown.classList.add('hidden');
    searchActiveIdx = -1;
  };

  const selectSearchHit = async (hit) => {
    if (!hit) return;
    hideSearchDropdown();
    document.body.classList.remove('mob-menu-open');
    const shouldSim = state.profile !== 'public' && state.serverConfig?.features?.allow_simulation !== false;
    const label = hit.name || hit.display_name?.split(',')[0]?.trim() || searchInput.value.trim();
    if (searchInput) searchInput.value = label;
    const geo = hit.geojson;
    const isAdminPoly = (hit.class === 'boundary' || hit.type === 'administrative')
      && geo && (geo.type === 'Polygon' || geo.type === 'MultiPolygon');
    if (isAdminPoly) {
      state.activeBoundaryName = label;
      setCustomPresetLabel(label);
      await applyBoundaryGeometry(geo, shouldSim);
      if (state.profile === 'public') {
        const matched = PRESETS.find((p) => p.liveBasin && (
          p.name.toLowerCase() === label.toLowerCase()
          || (label.toLowerCase() === 'malacca' && p.name.toLowerCase() === 'melaka')
        ));
        if (matched?.liveBasin) await tryLoadPrecomputedLive(matched.liveBasin);
      }
      return;
    }
    const lat = parseFloat(hit.lat);
    const lon = parseFloat(hit.lon);
    if (!Number.isFinite(lat) || !Number.isFinite(lon)) return;
    clearBoundaryFocus();
    state.center = { lat, lon };
    state.cachedDem = null;
    setCustomPresetLabel(label);
    map.flyTo({ center: [lon, lat], zoom: 14.2, duration: 900 });
    if (shouldSim) runSimulation(false);
  };

  const renderSearchDropdown = (hits, statusMsg = '') => {
    if (!searchDropdown) return;
    searchDropdown.replaceChildren();
    searchHits = hits;
    searchActiveIdx = -1;
    if (statusMsg) {
      const msg = document.createElement('div');
      msg.className = 'search-result-empty';
      msg.textContent = statusMsg;
      searchDropdown.appendChild(msg);
      searchDropdown.classList.remove('hidden');
      return;
    }
    if (!hits.length) {
      const empty = document.createElement('div');
      empty.className = 'search-result-empty';
      empty.textContent = 'No matching places found.';
      searchDropdown.appendChild(empty);
      searchDropdown.classList.remove('hidden');
      return;
    }
    hits.forEach((hit, i) => {
      const btn = document.createElement('button');
      btn.type = 'button';
      btn.className = 'search-result-item';
      btn.dataset.idx = String(i);
      const primary = hit.name || hit.display_name?.split(',')[0]?.trim() || 'Location';
      const rest = (hit.display_name || '')
        .split(',')
        .map((s) => s.trim())
        .filter((s, idx) => idx > 0 && s)
        .slice(0, 3)
        .join(', ');
      const nameEl = document.createElement('div');
      nameEl.className = 'search-result-name';
      nameEl.textContent = primary;
      btn.appendChild(nameEl);
      if (rest) {
        const subEl = document.createElement('div');
        subEl.className = 'search-result-sub';
        subEl.textContent = rest;
        btn.appendChild(subEl);
      }
      btn.addEventListener('click', (ev) => {
        ev.preventDefault();
        selectSearchHit(hit);
      });
      searchDropdown.appendChild(btn);
    });
    searchDropdown.classList.remove('hidden');
  };

  const fetchSearchSuggestions = async (raw) => {
    const q = raw.trim();
    if (q.length < 3) {
      hideSearchDropdown();
      return;
    }
    const seq = ++searchSeq;
    const sKey = `search6:${q.toLowerCase()}`;
    let hits = readNominatimCache(sKey);
    if (!Array.isArray(hits)) {
      renderSearchDropdown([], 'Searching…');
      try {
        let url = `https://nominatim.openstreetmap.org/search?format=json&addressdetails=1&polygon_geojson=1&polygon_threshold=0.005&limit=6&q=${encodeURIComponent(q)}`;
        const ab = state.serverConfig?.alert_bounds;
        if (Array.isArray(ab) && ab.length === 4) {
          url += `&viewbox=${ab[0]},${ab[3]},${ab[2]},${ab[1]}`;
        }
        const resp = await fetch(url);
        if (!resp.ok) throw new Error(`HTTP ${resp.status}`);
        const data = await resp.json();
        hits = Array.isArray(data) ? data : [];
        if (hits.length) writeNominatimCache(sKey, hits);
      } catch (_) {
        if (seq === searchSeq) renderSearchDropdown([], 'Search temporarily unavailable.');
        return;
      }
    }
    if (seq !== searchSeq) return;
    renderSearchDropdown(hits);
  };

  searchInput?.addEventListener('input', (e) => {
    const raw = e.target.value.trim();
    if (searchTimer) clearTimeout(searchTimer);
    const parts = raw.split(',').map((v) => parseFloat(v.trim()));
    if (parts.length === 2 && Number.isFinite(parts[0]) && Number.isFinite(parts[1])) {
      hideSearchDropdown();
      return;
    }
    if (raw.length < 3) {
      hideSearchDropdown();
      return;
    }
    searchTimer = setTimeout(() => fetchSearchSuggestions(raw), 350);
  });

  searchInput?.addEventListener('keydown', async (e) => {
    if (e.key === 'Escape') {
      hideSearchDropdown();
      return;
    }
    if (e.key === 'ArrowDown' && searchHits.length > 0 && !searchDropdown?.classList.contains('hidden')) {
      e.preventDefault();
      searchActiveIdx = (searchActiveIdx + 1) % searchHits.length;
      searchDropdown.querySelectorAll('.search-result-item').forEach((el, i) => el.classList.toggle('active', i === searchActiveIdx));
      return;
    }
    if (e.key === 'ArrowUp' && searchHits.length > 0 && !searchDropdown?.classList.contains('hidden')) {
      e.preventDefault();
      searchActiveIdx = (searchActiveIdx - 1 + searchHits.length) % searchHits.length;
      searchDropdown.querySelectorAll('.search-result-item').forEach((el, i) => el.classList.toggle('active', i === searchActiveIdx));
      return;
    }
    if (e.key !== 'Enter') return;
    e.preventDefault();
    if (!searchDropdown?.classList.contains('hidden') && searchHits.length > 0) {
      selectSearchHit(searchHits[searchActiveIdx >= 0 ? searchActiveIdx : 0]);
      return;
    }
    const raw = e.target.value.trim();
    if (!raw) return;
    const parts = raw.split(',').map((v) => parseFloat(v.trim()));
    if (parts.length === 2 && Number.isFinite(parts[0]) && Number.isFinite(parts[1])) {
      hideSearchDropdown();
      clearBoundaryFocus();
      state.center = { lat: parts[0], lon: parts[1] };
      state.cachedDem = null;
      setCustomPresetLabel(`Custom · ${parts[0].toFixed(4)}, ${parts[1].toFixed(4)}`);
      map.flyTo({ center: [parts[1], parts[0]], zoom: 14.2, duration: 800 });
      if (state.profile !== 'public' && state.serverConfig?.features?.allow_simulation !== false) {
        runSimulation(false);
      }
      return;
    }
    if (searchTimer) clearTimeout(searchTimer);
    await fetchSearchSuggestions(raw);
  });

  document.addEventListener('click', (e) => {
    if (!e.target.closest('.search-input-wrap')) hideSearchDropdown();
  });

  document.querySelectorAll('[data-profile]').forEach((el) => {
    el.addEventListener('click', () => setUiProfile(el.dataset.profile, true));
  });
  document.querySelectorAll('[data-tool]').forEach((el) => {
    el.addEventListener('click', () => {
      const next = el.dataset.tool;
      setTool(state.tool === next ? null : next);
    });
  });
  $('btn-tool-hud-done')?.addEventListener('click', () => setTool(null));
  $('bund-height')?.addEventListener('change', () => updateToolHud());
  document.querySelectorAll('[data-layer]').forEach((el) => {
    el.addEventListener('click', () => {
      state.displayPrefs.layer = el.dataset.layer;
      setLayer(el.dataset.layer);
      saveUserPrefs({ displayPrefs: state.displayPrefs });
    });
  });

  $('btn-open-layers').addEventListener('click', openLayersModal);
  $('btn-layers-close').addEventListener('click', () => $('layers-modal').classList.add('hidden'));
  $('btn-layers-cancel').addEventListener('click', () => $('layers-modal').classList.add('hidden'));
  $('btn-layers-apply').addEventListener('click', applyLayersModalDraft);
  $('btn-layers-reset').addEventListener('click', () => {
    state.displayPrefs = {
      showFlood: true, showRivers: true, showBoundary: true, showMarkers: true,
      showParticles: true, is3D: true, showLabels: true, basemap: 'topo', layer: 'depth',
      depthCutoffM: 0.06, floodOpacity: 0.95, riverOpacity: 0.72,
      units: 'metric', clock: state.displayPrefs.clock || '12h',
      timezone: state.displayPrefs.timezone || 'local',
      showMetrics: true, showLegend: true,
    };
    saveUserPrefs({ displayPrefs: state.displayPrefs });
    populateLayersModal();
    applyDisplayPrefsToMap();
    $('layers-modal').classList.add('hidden');
  });
  $('opt-flood-opacity').addEventListener('input', (e) => { $('val-flood-opacity').textContent = `${e.target.value}%`; });
  $('opt-river-opacity').addEventListener('input', (e) => { $('val-river-opacity').textContent = `${e.target.value}%`; });

  $('btn-open-sim').addEventListener('click', openSimModal);
  $('btn-sim-close').addEventListener('click', () => $('sim-modal').classList.add('hidden'));
  $('btn-sim-cancel').addEventListener('click', () => $('sim-modal').classList.add('hidden'));
  if ($('opt-cutoff')) {
    $('opt-cutoff').addEventListener('input', (e) => {
      const cm = Math.round((parseFloat(e.target.value) || 0.08) * 100);
      if ($('val-cutoff')) $('val-cutoff').textContent = `${cm} cm`;
    });
  }
  $('btn-sim-apply').addEventListener('click', () => applySimModalDraft(false));
  $('btn-sim-apply-run')?.addEventListener('click', () => applySimModalDraft(true));
  $('btn-sim-fork')?.addEventListener('click', () => {
    state.draftParentRunId = state.activeRunId || null;
    state.draftParentSeq = state.activeRunSeq || null;
    setSimPhase('draft');
    const fromTxt = state.draftParentSeq ? ` (from #${state.draftParentSeq})` : '';
    showToast(`Cloned into new draft${fromTxt} — modify parameters or bunds, then click Run Simulation.`);
  });
  $('btn-sim-new')?.addEventListener('click', () => {
    startCleanSimDraft();
  });
  $('btn-dir-close')?.addEventListener('click', () => $('sim-dir-drawer')?.classList.add('hidden'));
  $('btn-dir-new')?.addEventListener('click', () => {
    $('sim-dir-drawer')?.classList.add('hidden');
    startCleanSimDraft();
  });
  $('btn-dir-save-draft')?.addEventListener('click', () => saveDraftConfigToDir());
  document.querySelectorAll('[data-dir-filter]').forEach((btn) => {
    btn.addEventListener('click', () => {
      state.simDirFilter = btn.dataset.dirFilter || 'all';
      document.querySelectorAll('[data-dir-filter]').forEach((b) => b.classList.toggle('active', b === btn));
      renderSimDirList();
    });
  });
  $('btn-mob-tools')?.addEventListener('click', () => {
    const opening = !document.body.classList.contains('mob-tools-open');
    document.body.classList.remove('mob-summary-open', 'mob-layers-open', 'mob-menu-open');
    document.body.classList.toggle('mob-tools-open', opening);
  });
  if ($('sim-storm-drain')) {
    $('sim-storm-drain').addEventListener('input', (e) => {
      updateStormDrainLabel(parseInt(e.target.value, 10) || 0);
    });
  }
  if ($('sim-storm-drain-file')) {
    $('sim-storm-drain-file').addEventListener('change', async (e) => {
      const file = e.target.files?.[0];
      if (!file) return;
      try {
        const parsed = JSON.parse(await file.text());
        const arr = Array.isArray(parsed) ? parsed : (Array.isArray(parsed?.values) ? parsed.values : null);
        if (!arr || arr.length < 16) {
          throw new Error('Expected JSON array of 0..1 drain capacity scores');
        }
        state.stormDrainGrid = arr.map((v) => Math.min(1, Math.max(0, Number(v) || 0)));
        updateStormDrainGridStatus();
      } catch (err) {
        showToast(`Drain grid error: ${err.message}`);
      }
      e.target.value = '';
    });
  }
  if ($('sim-storm-drain-clear')) {
    $('sim-storm-drain-clear').addEventListener('click', () => {
      state.stormDrainGrid = null;
      updateStormDrainGridStatus();
    });
  }
  $('btn-sim-reset').addEventListener('click', () => {
    state.simConfig = {
      mode: 'forecast', horizon: '5d', rainMult: 1.0, stressMmDay: 150, stressDays: 3, stressPadM: 0,
      rainfallMmHr: 280, durationS: 360, hyetograph: 'peak-storm', soil: 'impervious',
      boundary: 'transmissive', manningN: 0.035, windX: 0, startDry: false,
      enableEvap: true, enableDrain: true, tideMode: 'live', compute: 'auto', stormDrainScore: 0.5, urbanDrainMmHr: 0, stormStops: [],
      initialStateSource: 'dry', drainageSchedule: [], windSchedule: [],
    };
    populateSimModal();
  });
  $('btn-storm-stop-add')?.addEventListener('click', () => {
    const stops = Array.isArray(state.draftStormStops) ? state.draftStormStops : [];
    const lastEnd = stops.length > 0 ? (Number(stops[stops.length - 1].end_min) || 0) : 0;
    stops.push({ start_min: lastEnd, end_min: lastEnd + 60, rain_mm_hr: 0 });
    state.draftStormStops = stops;
    renderSimStormStopsEditor();
  });
  document.querySelectorAll('[data-storm-preset]').forEach((btn) => {
    btn.addEventListener('click', () => {
      const kind = btn.dataset.stormPreset;
      if (kind === 'burst') {
        state.draftStormStops = [
          { start_min: 0, end_min: 60, rain_mm_hr: 0 },
          { start_min: 60, end_min: 120, rain_mm_hr: 55 },
          { start_min: 120, end_min: 360, rain_mm_hr: 0 },
        ];
        if ($('sim-urban-drain')) $('sim-urban-drain').value = '30';
      } else if (kind === 'forecast-6h') {
        const src = Array.isArray(state.hourlyRainMm) && state.hourlyRainMm.length >= 6
          ? state.hourlyRainMm.slice(0, 6)
          : [0, 12, 28, 18, 6, 0];
        state.draftStormStops = src.map((r, i) => ({
          start_min: i * 60,
          end_min: (i + 1) * 60,
          rain_mm_hr: Number((Math.max(0, Number(r) || 0)).toFixed(1)),
        }));
      } else if (kind === 'storm-100yr') {
        state.draftStormStops = [
          { start_min: 0, end_min: 30, rain_mm_hr: 0 },
          { start_min: 30, end_min: 90, rain_mm_hr: 220 },
          { start_min: 90, end_min: 360, rain_mm_hr: 0 },
        ];
      } else {
        state.draftStormStops = [];
      }
      renderSimStormStopsEditor();
    });
  });
  document.querySelectorAll('[data-sim-tab]').forEach((el) => {
    el.addEventListener('click', () => switchSimTab(el.dataset.simTab));
  });
  $('sim-stress-preset').addEventListener('change', (e) => {
    if (e.target.value !== 'custom') $('sim-stress-mm-day').value = e.target.value;
  });
  $('btn-stress-pick').addEventListener('click', () => {
    state.pickingStressSite = true;
    document.body.classList.add('picking-site');
    $('sim-modal').classList.add('hidden');
    showToast('Click anywhere on the map to select your site (Esc to cancel).');
  });

  $('btn-share').addEventListener('click', copyShareLink);
  $('btn-sim-abort').addEventListener('click', () => {
    if (state.activeAbort) {
      state.activeAbort.abort();
    } else {
      if (state.simWorker) {
        try { state.simWorker.terminate(); } catch (_) {}
        state.simWorker = null;
      }
      setSimProgress(null);
      if (state.profile === 'researcher') setSimPhase('draft');
    }
  });
  $('btn-toast-close').addEventListener('click', () => $('toast-bar').classList.add('hidden'));
  $('btn-toast-retry').addEventListener('click', () => {
    $('toast-bar').classList.add('hidden');
    runSimulation(state.lastCompareMode);
  });
  $('btn-sv-close').addEventListener('click', clearLivePin);
  $('sv-ffe-select').addEventListener('input', () => renderSiteVerdict(true));
  $('sv-ffe-select').addEventListener('change', () => renderSiteVerdict(false));
  $('btn-sv-raise').addEventListener('click', () => {
    if (!state.verdictTarget) return;
    state.stressSite = { lat: state.verdictTarget.lat, lon: state.verdictTarget.lon };
    state.simConfig.mode = 'stress';
    state.simConfig.stressPadM = 0.8;
    clearLivePin();
    openSimModal();
  });
  $('btn-inspector-pin').addEventListener('click', () => {
    if (!state.selectedCell) return;
    const exists = state.pinnedProbes.some((p) => p.col === state.selectedCell.col && p.row === state.selectedCell.row);
    if (!exists) {
      if (state.pinnedProbes.length >= 3) state.pinnedProbes.shift();
      state.pinnedProbes.push({ ...state.selectedCell });
      showToast(`Pinned probe (${state.selectedCell.col}, ${state.selectedCell.row}) · ${state.pinnedProbes.length} pinned.`);
    }
    renderHydrographInspector();
  });

  const togglePlay = () => {
    state.playing = !state.playing;
    const icon = state.playing ? '❚❚' : '▶';
    if ($('btn-play')) $('btn-play').textContent = icon;
    if ($('fb-play')) $('fb-play').textContent = icon;
  };
  if ($('fb-play')) $('fb-play').addEventListener('click', togglePlay);
  const setPlaybackSpeed = (val) => {
    const clamped = Math.round(Math.min(5, Math.max(0.25, Number(val) || 1)) * 4) / 4;
    state.speed = clamped;
    const lbl = `${clamped}x`;
    if ($('btn-speed')) $('btn-speed').textContent = lbl;
    if ($('fb-speed')) $('fb-speed').textContent = lbl;
    if ($('speed-slider')) $('speed-slider').value = String(clamped);
    if ($('fb-speed-slider')) $('fb-speed-slider').value = String(clamped);
    if ($('sim-play-speed')) $('sim-play-speed').value = String(clamped);
    if ($('sim-play-speed-val')) $('sim-play-speed-val').textContent = lbl;
  };
  window.setArusPlaybackSpeed = setPlaybackSpeed;
  if ($('speed-slider')) $('speed-slider').addEventListener('input', (e) => setPlaybackSpeed(e.target.value));
  if ($('fb-speed-slider')) $('fb-speed-slider').addEventListener('input', (e) => setPlaybackSpeed(e.target.value));
  if ($('sim-play-speed')) $('sim-play-speed').addEventListener('input', (e) => {
    const v = Math.round(Math.min(5, Math.max(0.25, parseFloat(e.target.value) || 1)) * 4) / 4;
    if ($('sim-play-speed-val')) $('sim-play-speed-val').textContent = `${v}x`;
  });
  if ($('fb-track')) {
    const scrubForecast = (ev) => {
      if (!state.frames.length) return;
      const rect = $('fb-track').getBoundingClientRect();
      const frac = Math.min(1, Math.max(0, (ev.clientX - rect.left) / Math.max(1, rect.width)));
      state.playing = false;
      if ($('btn-play')) $('btn-play').textContent = '▶';
      if ($('fb-play')) $('fb-play').textContent = '▶';
      if (state.spanHours > 0) {
        const cal = getForecastBarCalendarWindow();
        const minFrameHr = state.frames.length ? Math.round((state.frames[0].time_s || 0) / 3600) : 0;
        const maxFrameHr = state.spanHours;
        let nextHr;
        if (cal) {
          const targetMs = cal.d1MidnightMs + frac * cal.barSpanMs;
          const baseSnap15Ms = Math.floor(cal.baseMs / 900_000) * 900_000;
          const minObsHr = Math.min(minFrameHr, Math.floor((cal.d1MidnightMs - baseSnap15Ms) / 3600_000));
          nextHr = Math.min(maxFrameHr, Math.max(minObsHr, Math.round((targetMs - baseSnap15Ms) / 3600_000)));
        } else {
          nextHr = Math.round(frac * state.spanHours);
        }
        const nextIdx = findNearestFrameIdxByHour(state.frames, nextHr);
        if (nextHr !== state.forecastHour || nextIdx !== state.frameIdx) {
          state.forecastHour = nextHr;
          state.frameIdx = nextIdx;
          $('scrubber').value = String(state.frameIdx);
          updateTimeReadout();
          renderFloodCanvas(true);
        }
      } else {
        const nextIdx = Math.round(frac * (state.frames.length - 1));
        if (nextIdx !== state.frameIdx) {
          state.forecastHour = null;
          state.frameIdx = nextIdx;
          $('scrubber').value = String(state.frameIdx);
          updateTimeReadout();
          renderFloodCanvas(true);
        }
      }
    };
    let dragging = false;
    let segPointerDown = false;
    let segStartX = 0;
    let suppressNextSegClick = false;
    const startDrag = (e) => {
      e.preventDefault();
      dragging = true;
      try { e.currentTarget.setPointerCapture(e.pointerId); } catch (_) {}
      scrubForecast(e);
    };
    const moveDrag = (e) => {
      if (segPointerDown && !dragging && Math.abs(e.clientX - segStartX) >= 6) {
        dragging = true;
        suppressNextSegClick = true;
      }
      if (!dragging) return;
      e.preventDefault();
      scrubForecast(e);
    };
    const endDrag = () => {
      dragging = false;
      segPointerDown = false;
    };
    for (const target of [$('fb-track'), $('fb-callout')].filter(Boolean)) {
      target.addEventListener('pointerdown', startDrag);
      target.addEventListener('pointermove', moveDrag);
      target.addEventListener('pointerup', endDrag);
      target.addEventListener('pointercancel', endDrag);
    }
    if ($('fb-segments')) {
      const segs = $('fb-segments');
      segs.addEventListener('pointerdown', (e) => {
        segPointerDown = true;
        segStartX = e.clientX;
        suppressNextSegClick = false;
        try { segs.setPointerCapture(e.pointerId); } catch (_) {}
      });
      segs.addEventListener('pointermove', moveDrag);
      segs.addEventListener('pointerup', endDrag);
      segs.addEventListener('pointercancel', endDrag);
    }
    window.addEventListener('pointermove', moveDrag);
    window.addEventListener('pointerup', endDrag);
    window._fbSuppressClick = () => {
      if (!suppressNextSegClick) return false;
      suppressNextSegClick = false;
      return true;
    };
  }
  if ($('fb-segments')) {
    $('fb-segments').addEventListener('click', (e) => {
      if (window._fbSuppressClick && window._fbSuppressClick()) return;
      const seg = e.target.closest('.fb-seg');
      if (!seg || !state.frames.length) return;
      const all = Array.from(document.querySelectorAll('#fb-segments .fb-seg'));
      const i = all.indexOf(seg);
      if (i < 0) return;
      state.playing = false;
      if ($('btn-play')) $('btn-play').textContent = '▶';
      if ($('fb-play')) $('fb-play').textContent = '▶';
      if (state.spanHours > 0) {
        const cal = getForecastBarCalendarWindow();
        const minFrameHr = state.frames.length ? Math.round((state.frames[0].time_s || 0) / 3600) : 0;
        const maxFrameHr = state.spanHours;
        if (cal) {
          const baseSnap15Ms = Math.floor(cal.baseMs / 900_000) * 900_000;
          // D1 click jumps to Now (0); D2..D6 clicks jump to 00:00 local of that day.
          const targetMs = i === 0 ? cal.nowMs : (cal.d1MidnightMs + i * 86_400_000);
          state.forecastHour = Math.min(maxFrameHr, Math.max(minFrameHr, Math.round((targetMs - baseSnap15Ms) / 3600_000)));
        } else {
          state.forecastHour = Math.min(state.spanHours, Math.round((i / Math.max(1, all.length)) * state.spanHours));
        }
        state.frameIdx = findNearestFrameIdxByHour(state.frames, state.forecastHour);
      } else {
        state.forecastHour = null;
        state.frameIdx = Math.min(state.frames.length - 1, Math.round((i / Math.max(1, all.length)) * (state.frames.length - 1)));
      }
      $('scrubber').value = String(state.frameIdx);
      updateTimeReadout();
      renderFloodCanvas(true);
    });
  }

  ['sources-modal', 'layers-modal', 'sim-modal', 'rec-preview-modal', 'app-settings-modal', 'about-modal'].forEach((id) => {
    const el = $(id);
    if (el) el.addEventListener('click', (e) => {
      if (e.target === el) {
        if (id === 'rec-preview-modal') closeRecPreviewModal();
        else el.classList.add('hidden');
      }
    });
  });
  $('btn-mobile-menu')?.addEventListener('click', (e) => {
    e.stopPropagation();
    const open = document.body.classList.toggle('mob-menu-open');
    if (open) {
      document.body.classList.remove('mob-summary-open', 'mob-layers-open', 'mob-tools-open');
      $('alerts-dropdown')?.classList.add('hidden');
    }
  });
  $('btn-mob-summary')?.addEventListener('click', (e) => {
    e.stopPropagation();
    const open = document.body.classList.toggle('mob-summary-open');
    if (open) {
      document.body.classList.remove('mob-menu-open', 'mob-layers-open', 'mob-tools-open');
      $('alerts-dropdown')?.classList.add('hidden');
    }
  });
  $('btn-mob-layers')?.addEventListener('click', (e) => {
    e.stopPropagation();
    const open = document.body.classList.toggle('mob-layers-open');
    if (open) {
      document.body.classList.remove('mob-menu-open', 'mob-summary-open', 'mob-tools-open');
      $('alerts-dropdown')?.classList.add('hidden');
    }
  });
  document.querySelectorAll('.top-actions button').forEach((b) => {
    b.addEventListener('click', () => document.body.classList.remove('mob-menu-open'));
  });
  $('btn-focus-clear')?.addEventListener('click', clearBoundaryFocus);
  $('btn-app-settings')?.addEventListener('click', () => openAppSettingsModal(false));
  $('btn-save-view')?.addEventListener('click', () => openAppSettingsModal(true));
  $('btn-app-settings-close')?.addEventListener('click', () => $('app-settings-modal')?.classList.add('hidden'));
  $('opt-timezone')?.addEventListener('change', (e) => {
    state.displayPrefs.timezone = e.target.value || 'local';
    saveUserPrefs({ displayPrefs: state.displayPrefs });
    renderForecastSegments();
    updateTimeReadout();
    showToast(`Timezone set to ${state.displayPrefs.timezone === 'local' ? `Browser Local (${getBrowserTimeZone()})` : state.displayPrefs.timezone}.`);
  });
  $('opt-settings-clock')?.addEventListener('change', (e) => {
    state.displayPrefs.clock = e.target.value === '24h' ? '24h' : '12h';
    if ($('opt-clock')) $('opt-clock').value = state.displayPrefs.clock;
    saveUserPrefs({ displayPrefs: state.displayPrefs });
    updateTimeReadout();
  });
  document.querySelectorAll('[data-settings-tab]').forEach((btn) => {
    btn.addEventListener('click', () => {
      const tab = btn.dataset.settingsTab;
      document.querySelectorAll('[data-settings-tab]').forEach((b) => b.classList.toggle('active', b === btn));
      $('settings-pane-locations')?.classList.toggle('hidden', tab !== 'locations');
      $('settings-pane-general')?.classList.toggle('hidden', tab !== 'general');
    });
  });
  $('loc-kind')?.addEventListener('change', () => {
    const isBoundary = $('loc-kind').value === 'boundary';
    $('loc-point-fields')?.classList.toggle('hidden', isBoundary);
    $('loc-boundary-fields')?.classList.toggle('hidden', !isBoundary);
  });
  $('btn-loc-use-view')?.addEventListener('click', () => {
    if (!map) return;
    const c = map.getCenter();
    if ($('loc-lat')) $('loc-lat').value = c.lat.toFixed(4);
    if ($('loc-lon')) $('loc-lon').value = c.lng.toFixed(4);
    if ($('loc-zoom')) $('loc-zoom').value = map.getZoom().toFixed(1);
    if ($('loc-pitch')) $('loc-pitch').value = String(Math.round(map.getPitch()));
    if ($('loc-bearing')) $('loc-bearing').value = String(Math.round(map.getBearing()));
  });
  $('btn-loc-add')?.addEventListener('click', addOrUpdateCustomLocation);
  $('btn-loc-new')?.addEventListener('click', () => {
    editingCustomLocId = null;
    if ($('loc-name')) $('loc-name').value = '';
    if ($('loc-query')) $('loc-query').value = '';
    if ($('loc-lat')) $('loc-lat').value = '';
    if ($('loc-lon')) $('loc-lon').value = '';
    if ($('loc-zoom')) $('loc-zoom').value = '11.5';
    if ($('loc-pitch')) $('loc-pitch').value = '0';
    if ($('loc-bearing')) $('loc-bearing').value = '0';
    setLocFormDisabled(false);
    $('loc-name')?.focus();
  });
  $('btn-settings-reset-default')?.addEventListener('click', () => {
    saveUserPrefs({ default_location_id: null, last_center: null });
    renderManageLocationsList();
    showToast('Reset default startup view to server default.');
  });
  $('btn-settings-clear-locs')?.addEventListener('click', () => {
    saveCustomLocations([]);
    rebuildPresetDropdown();
    renderManageLocationsList();
    showToast('Cleared all custom locations.');
  });
  $('btn-alerts')?.addEventListener('click', (e) => {
    e.stopPropagation();
    document.body.classList.remove('mob-menu-open', 'mob-summary-open', 'mob-layers-open');
    $('alerts-dropdown')?.classList.toggle('hidden');
  });
  document.addEventListener('click', (e) => {
    const dd = $('alerts-dropdown');
    if (dd && !dd.classList.contains('hidden') && !e.target.closest('.alerts-wrap')) {
      dd.classList.add('hidden');
    }
  });
  $('btn-rec-close')?.addEventListener('click', closeRecPreviewModal);
  $('btn-rec-dismiss')?.addEventListener('click', closeRecPreviewModal);
  $('btn-saved-sims')?.addEventListener('click', openSavedSimsModal);
  refreshSavedCountBadge();

  window.addEventListener('keydown', (e) => {
    if (state.simPhase === 'solving') {
      if (e.key === 'Escape' && state.activeAbort) {
        state.activeAbort.abort();
      }
      e.preventDefault();
      return;
    }
    const tag = (e.target && e.target.tagName || '').toLowerCase();
    const typing = tag === 'input' || tag === 'select' || tag === 'textarea';
    if (e.key === 'Escape') {
      ['sources-modal', 'layers-modal', 'sim-modal', 'app-settings-modal', 'about-modal'].forEach((id) => { const el = $(id); if (el) el.classList.add('hidden'); });
      $('sim-dir-drawer')?.classList.add('hidden');
      $('alerts-dropdown')?.classList.add('hidden');
      closeRecPreviewModal();
      setPinDropMode(false);
      if (state.pickingStressSite) {
        state.pickingStressSite = false;
        document.body.classList.remove('picking-site');
        showToast('Site pick cancelled.');
      } else if (state.profile === 'researcher' && state.tool) {
        setTool(null);
      }
      return;
    }
    if (typing || e.ctrlKey || e.metaKey || e.altKey) return;
    if (e.key === ' ') {
      e.preventDefault();
      togglePlay();
    } else if (e.key === 'ArrowRight' && state.frames.length) {
      e.preventDefault();
      state.playing = false;
      if ($('btn-play')) $('btn-play').textContent = '▶';
      if ($('fb-play')) $('fb-play').textContent = '▶';
      if (state.profile === 'researcher') state.forecastHour = null;
      state.frameIdx = (state.frameIdx + 1) % state.frames.length;
      $('scrubber').value = String(state.frameIdx);
      updateTimeReadout();
      renderFloodCanvas(true);
    } else if (e.key === 'ArrowLeft' && state.frames.length) {
      e.preventDefault();
      state.playing = false;
      if ($('btn-play')) $('btn-play').textContent = '▶';
      if ($('fb-play')) $('fb-play').textContent = '▶';
      if (state.profile === 'researcher') state.forecastHour = null;
      state.frameIdx = (state.frameIdx - 1 + state.frames.length) % state.frames.length;
      $('scrubber').value = String(state.frameIdx);
      updateTimeReadout();
      renderFloodCanvas(true);
    } else if (state.profile === 'researcher') {
      const k = e.key.toLowerCase();
      if (k === 'v') { setTool(null); }
      else if (k === 'b') { setTool('pick'); }
      else if (k === 'l') { setTool('bund'); }
      else if (k === 'p') { setTool('pond'); }
      else if (k === 'm') { setTool('floodpin'); }
      else if (k === 'i') { setTool('inspect'); }
      else if (k === 'x') { setTool('xsection'); }
    }
  });

  $('btn-env').addEventListener('click', () => {
    state.envelopeMode = !state.envelopeMode;
    $('btn-env').textContent = state.envelopeMode ? 'Peak' : 'Step';
    $('btn-env').classList.toggle('active', state.envelopeMode);
    updateTimeReadout();
    updateLiveMetrics();
    renderFloodCanvas(true);
  });

  $('btn-particles').addEventListener('click', () => {
    state.particlesOn = !state.particlesOn;
    state.displayPrefs.showParticles = state.particlesOn;
    $('btn-particles').classList.toggle('active', state.particlesOn);
    if (map && layersReady && map.getLayer('arus-particles-line')) {
      map.setLayoutProperty('arus-particles-line', 'visibility', state.particlesOn && state.displayPrefs.showFlood ? 'visible' : 'none');
    }
    saveUserPrefs({ displayPrefs: state.displayPrefs });
    renderFloodCanvas(true);
  });

  $('btn-play').addEventListener('click', () => {
    state.playing = !state.playing;
    $('btn-play').textContent = state.playing ? '❚❚' : '▶';
  });

  $('scrubber').addEventListener('input', (e) => {
    state.playing = false;
    $('btn-play').textContent = '▶';
    if (state.profile === 'researcher') state.forecastHour = null;
    state.frameIdx = parseInt(e.target.value, 10) || 0;
    updateTimeReadout();
    if (state.xsecPts.length === 2) renderCrossSectionInspector();
    else if (state.selectedCell) renderHydrographInspector();
    renderFloodCanvas(true);
  });

  $('btn-iv-undo').addEventListener('click', () => {
    if (Array.isArray(state.interventionStrokes) && state.interventionStrokes.length > 0) {
      state.interventionStrokes.pop();
      rebuildInterventionsFromStrokes();
    } else if (state.interventions.length > 0) {
      state.interventions.pop();
    }
    state.lastBundCell = null;
    state.staticVectorsDirty = true;
    updateInterventionBar();
    renderFloodCanvas(true);
  });
  $('btn-iv-clear').addEventListener('click', () => {
    state.interventionStrokes = [];
    state.interventions = [];
    state.baselineInterventions = [];
    state.lastBundCell = null;
    state.staticVectorsDirty = true;
    updateInterventionBar();
    renderFloodCanvas(true);
  });
  if ($('btn-iv-breach')) {
    $('btn-iv-breach').addEventListener('click', () => {
      if (state.interventions.length === 0) return;
      const mid = state.interventions[Math.floor(state.interventions.length / 2)];
      const [minLon, minLat, maxLon, maxLat] = state.grid.metadata.wgs84_bounds;
      const lon = minLon + ((mid.col + 0.5) / state.grid.metadata.cols) * (maxLon - minLon);
      const lat = minLat + ((mid.row + 0.5) / state.grid.metadata.rows) * (maxLat - minLat);
      breachBund(lat, lon, 2);
      showToast('Punched breach gap in bund. Click Compare vs Baseline to view Breach Impact Δh.');
    });
  }
  if ($('btn-fp-clear')) {
    $('btn-fp-clear').addEventListener('click', () => {
      state.observedGauges = [];
      state.staticVectorsDirty = true;
      updateFloodPinBar();
      updateFloodPinsLayer();
      renderScenarioObjects();
      showToast('Cleared observed flood pins.');
    });
  }
  $('btn-run').addEventListener('click', () => runSimulation(false));
  if ($('sim-fidelity-preset')) {
    $('sim-fidelity-preset').addEventListener('change', () => {
      const val = $('sim-fidelity-preset').value;
      state.simConfig.fidelityPreset = FIDELITY_PRESETS[val] ? val : 'balanced';
      updateFidelityPresetNote();
      saveUserPrefs({ simConfig: state.simConfig });
    });
  }
  $('btn-storm-test')?.addEventListener('click', () => {
    state.simConfig.mode = 'forecast';
    state.simConfig.rainfallMmHr = 220;
    state.simConfig.durationS = 600;
    state.spatialRainGrid = null;
    state.spanHours = 0;
    runSimulation(state.interventions.length > 0);
  });
  $('btn-compare').addEventListener('click', () => runSimulation(true));
  $('btn-nwp').addEventListener('click', fetchLiveMultiModelNwp);
  $('btn-nwp-apply').addEventListener('click', () => {
    if (state.nwpPeakMmHr !== null) {
      const clamped = Math.min(400, Math.max(40, Math.round(state.nwpPeakMmHr / 10) * 10));
      state.simConfig.rainfallMmHr = clamped;
      updateSimDraftSummary();
      showToast(`Applied ${clamped} mm/hr NWP peak to draft — click Run Simulation when ready.`);
    }
  });

  $('btn-export-asc').addEventListener('click', () => {
    if (!state.grid) return;
    if (state.runId && !state.runId.startsWith('local-')) {
      window.open(apiUrl(`api/v1/runs/${state.runId}/export/max-depth.asc`), '_blank');
      return;
    }
    const m = state.grid.metadata;
    const maxD = state.grid.envelope?.max_depth_m || state.frames[state.frames.length - 1]?.depth || [];
    const lines = [
      `ncols ${m.cols}`,
      `nrows ${m.rows}`,
      `xllcorner ${m.wgs84_bounds[0].toFixed(6)}`,
      `yllcorner ${m.wgs84_bounds[1].toFixed(6)}`,
      `cellsize ${((m.wgs84_bounds[2] - m.wgs84_bounds[0]) / m.cols).toFixed(8)}`,
      'NODATA_value -9999',
    ];
    for (let r = m.rows - 1; r >= 0; r--) {
      const row = [];
      for (let c = 0; c < m.cols; c++) {
        const i = r * m.cols + c;
        row.push(m.active_mask[i] ? (maxD[i] || 0).toFixed(4) : '-9999');
      }
      lines.push(row.join(' '));
    }
    downloadBlob(new Blob([lines.join('\n')], { type: 'text/plain;charset=utf-8' }), `arus-${state.runId || 'max-depth'}.asc`);
  });
  $('btn-export-csv').addEventListener('click', () => {
    if (!state.grid || !state.frames.length) return;
    if (state.runId && !state.runId.startsWith('local-')) {
      window.open(apiUrl(`api/v1/runs/${state.runId}/export/outlooks.csv`), '_blank');
      return;
    }
    const m = state.grid.metadata;
    const cut = state.displayPrefs.depthCutoffM || 0.08;
    const cellKm2 = (m.dx_m * m.dx_m) / 1_000_000;
    const rows = ['time_s,flooded_cells,flooded_area_km2,avg_depth_m,peak_depth_m'];
    for (const f of state.frames) {
      let n = 0, flooded = 0, sum = 0, peak = 0;
      for (let i = 0; i < f.depth.length; i++) {
        if (!m.active_mask[i]) continue;
        n++;
        const h = f.depth[i] || 0;
        sum += h;
        if (h >= cut) flooded++;
        if (h > peak) peak = h;
      }
      rows.push(`${f.time_s.toFixed(1)},${flooded},${(flooded * cellKm2).toFixed(4)},${(n ? sum / n : 0).toFixed(4)},${peak.toFixed(4)}`);
    }
    downloadBlob(new Blob([rows.join('\n')], { type: 'text/csv;charset=utf-8' }), `arus-${state.runId || 'outlooks'}.csv`);
  });
  $('btn-snap').addEventListener('click', captureSnapshotPng);
  $('btn-rec').addEventListener('click', toggleVideoRecording);

  $('btn-sources').addEventListener('click', openSourcesModal);
  $('btn-sources-close').addEventListener('click', () => $('sources-modal').classList.add('hidden'));
  const dismissAbout = () => {
    if ($('about-modal')) $('about-modal').classList.add('hidden');
    try { window.localStorage.setItem('arus.about.ack.v1', '1'); } catch (_) {}
  };
  $('btn-about')?.addEventListener('click', () => $('about-modal')?.classList.remove('hidden'));
  $('btn-about-close')?.addEventListener('click', dismissAbout);
  $('btn-about-ok')?.addEventListener('click', dismissAbout);
  $('btn-inspector-close').addEventListener('click', () => {
    $('inspector').classList.add('hidden');
    state.xsecPts = [];
    state.selectedCell = null;
    renderFloodCanvas(false);
  });

  $('file-asc').addEventListener('change', async (e) => {
    const file = e.target.files?.[0];
    if (!file) return;
    const text = await file.text();
    const d = 0.006;
    state.uploadedDem = {
      ascii_content: text,
      projected_crs: 'EPSG:3375',
      vertical_datum: 'local-uploaded-datum',
      wgs84_bounds: [state.center.lon - d, state.center.lat - d, state.center.lon + d, state.center.lat + d],
    };
    updateSimDraftSummary();
    showToast(`Loaded "${file.name}" into draft — click Run Simulation when ready.`);
  });
}

let activeRecorder = null;
let recordedChunks = [];

function downloadBlob(blob, filename) {
  const url = URL.createObjectURL(blob);
  const a = document.createElement('a');
  a.href = url;
  a.download = filename;
  a.click();
  setTimeout(() => URL.revokeObjectURL(url), 1000);
}

let snapInFlight = false;
function captureSnapshotPng() {
  if (!map || snapInFlight) return;
  snapInFlight = true;
  const snapBtn = $('btn-snap');
  if (snapBtn) snapBtn.disabled = true;
  map.once('render', () => {
    try {
      const src = map.getCanvas();
      const out = document.createElement('canvas');
      out.width = src.width;
      out.height = src.height;
      const ctx = out.getContext('2d');
      ctx.fillStyle = '#f8fafc';
      ctx.fillRect(0, 0, out.width, out.height);
      ctx.drawImage(src, 0, 0);
      drawRecordingHudOverlay(ctx, out.width, out.height);

      const title = $('po-title')?.textContent?.trim()
        || $('preset-select')?.selectedOptions?.[0]?.textContent?.trim()
        || 'view';
      const frameMs = getCurrentFrameEpochMs();
      const slug = title.toLowerCase().replace(/[^a-z0-9]+/g, '-').replace(/^-|-$/g, '').slice(0, 32) || 'view';
      const stamp = fmtMytSlug(frameMs);
      const filename = `arus-${slug}-${stamp}.png`;
      out.toBlob((blob) => {
        snapInFlight = false;
        if (snapBtn) snapBtn.disabled = false;
        if (blob) {
          downloadBlob(blob, filename);
          showToast(`PNG image downloaded (${filename}).`);
        } else {
          showToast('PNG export failed.');
        }
      }, 'image/png');
    } catch (_) {
      snapInFlight = false;
      if (snapBtn) snapBtn.disabled = false;
      showToast('PNG export failed.');
    }
  });
  map.triggerRepaint();
}

let activeRecRepaintTimer = null;
let lastRecBlobUrl = null;

function openRecPreviewModal(blob, filename) {
  if (lastRecBlobUrl) {
    try { URL.revokeObjectURL(lastRecBlobUrl); } catch (_) {}
  }
  lastRecBlobUrl = URL.createObjectURL(blob);
  const vid = $('rec-preview-video');
  const dl = $('btn-rec-download');
  const meta = $('rec-preview-meta');
  if (vid) {
    vid.src = lastRecBlobUrl;
    vid.currentTime = 0;
    vid.play().catch(() => {});
  }
  if (dl) {
    dl.href = lastRecBlobUrl;
    dl.download = filename;
    dl.onclick = () => showToast(`Video downloaded (${filename}).`);
  }
  if (meta) {
    const mb = (blob.size / (1024 * 1024)).toFixed(2);
    meta.textContent = `${filename} · ${mb} MB · Click Download Video to save where you choose.`;
  }
  $('rec-preview-modal')?.classList.remove('hidden');
}

function closeRecPreviewModal() {
  const vid = $('rec-preview-video');
  if (vid) { try { vid.pause(); } catch (_) {} }
  $('rec-preview-modal')?.classList.add('hidden');
}

function drawRecordingHudOverlay(ctx, W, H) {
  const dpr = window.devicePixelRatio || 1;
  const cssW = W / dpr;
  const s = dpr * Math.max(0.68, Math.min(1.0, cssW / 960));
  const pad = Math.round(16 * s);
  const title = $('po-title')?.textContent?.trim()
    || $('preset-select')?.selectedOptions?.[0]?.textContent?.trim()
    || 'Flood Outlook';
  const frameMs = getCurrentFrameEpochMs();
  const stamp = state.envelopeMode ? fmtEnvelopeRangeDisplay(true) : fmtMytDisplay(frameMs, true);
  const avgTxt = $('lm-avg')?.textContent?.trim() || '0.00 m';
  const peakTxt = $('lm-peak')?.textContent?.trim() || '0.00 m';
  const pctTxt = $('lm-pct')?.textContent?.trim() || '0%';
  const areaTxt = $('lm-stagnant')?.textContent?.trim() || '0.0 km²';
  const rainTxt = $('lm-rain')?.textContent?.trim() || '0.0 mm/hr';
  const riskTxt = $('lm-badge')?.textContent?.trim() || 'LOW';
  const trendTxt = $('lm-trend')?.textContent?.trim() || 'Current';
  const markerLeftPct = parseFloat($('lm-marker')?.style?.left || '0') || 0;
  const riskBg = riskTxt === 'DANGER' ? 'rgba(220, 38, 38, 0.16)'
    : riskTxt === 'HIGH' ? 'rgba(234, 88, 12, 0.16)'
    : riskTxt === 'MODERATE' ? 'rgba(217, 119, 6, 0.16)'
    : 'rgba(16, 185, 129, 0.16)';
  const riskFg = riskTxt === 'DANGER' ? '#b91c1c'
    : riskTxt === 'HIGH' ? '#c2410c'
    : riskTxt === 'MODERATE' ? '#b45309'
    : '#047857';

  ctx.save();
  const cardW = Math.round(286 * s);

  // 1. Top-left location + live MYT date/time card
  const headH = Math.round(58 * s);
  ctx.fillStyle = 'rgba(255, 255, 255, 0.93)';
  ctx.beginPath();
  ctx.roundRect(pad, pad, cardW, headH, Math.round(10 * s));
  ctx.fill();
  ctx.strokeStyle = 'rgba(15, 23, 42, 0.12)';
  ctx.lineWidth = Math.max(1, s);
  ctx.stroke();

  ctx.fillStyle = '#0f172a';
  ctx.font = `700 ${Math.round(14 * s)}px Inter, system-ui, sans-serif`;
  ctx.fillText(`ARUS · ${title}`.slice(0, 30), pad + Math.round(12 * s), pad + Math.round(23 * s));

  ctx.fillStyle = '#0284c7';
  ctx.font = `600 ${Math.round(12 * s)}px "JetBrains Mono", monospace`;
  ctx.fillText(stamp, pad + Math.round(12 * s), pad + Math.round(44 * s));

  // 2. Area Flood Index card (matching the live HUD gauge + 2x2 KPIs + Avg Rainfall bar)
  const afiY = pad + headH + Math.round(10 * s);
  const afiH = Math.round(202 * s);
  ctx.fillStyle = 'rgba(255, 255, 255, 0.93)';
  ctx.beginPath();
  ctx.roundRect(pad, afiY, cardW, afiH, Math.round(10 * s));
  ctx.fill();
  ctx.strokeStyle = 'rgba(15, 23, 42, 0.12)';
  ctx.stroke();

  const ix = pad + Math.round(12 * s);
  const iw = cardW - Math.round(24 * s);
  ctx.fillStyle = '#0f172a';
  ctx.font = `700 ${Math.round(12.5 * s)}px Inter, system-ui, sans-serif`;
  ctx.fillText('Area Flood Index', ix, afiY + Math.round(22 * s));

  // Severity badge on right
  const bW = Math.round(54 * s);
  const bH = Math.round(18 * s);
  const bX = ix + iw - bW;
  const bY = afiY + Math.round(9 * s);
  ctx.fillStyle = riskBg;
  ctx.beginPath();
  ctx.roundRect(bX, bY, bW, bH, Math.round(5 * s));
  ctx.fill();
  ctx.fillStyle = riskFg;
  ctx.font = `700 ${Math.round(9.5 * s)}px Inter, system-ui, sans-serif`;
  ctx.textAlign = 'center';
  ctx.fillText(riskTxt, bX + bW / 2, bY + Math.round(12.5 * s));

  // Trend label left of badge
  ctx.fillStyle = trendTxt.includes('Rising') ? '#dc2626' : (trendTxt.includes('Receding') ? '#059669' : '#64748b');
  ctx.font = `600 ${Math.round(10.5 * s)}px Inter, system-ui, sans-serif`;
  ctx.textAlign = 'right';
  ctx.fillText(trendTxt, bX - Math.round(8 * s), afiY + Math.round(22 * s));
  ctx.textAlign = 'left';

  // Gauge gradient bar + live marker dot
  const gY = afiY + Math.round(38 * s);
  const gH = Math.round(7 * s);
  const gGrad = ctx.createLinearGradient(ix, 0, ix + iw, 0);
  gGrad.addColorStop(0, '#10b981');
  gGrad.addColorStop(0.35, '#eab308');
  gGrad.addColorStop(0.7, '#f97316');
  gGrad.addColorStop(1, '#ef4444');
  ctx.fillStyle = gGrad;
  ctx.beginPath();
  ctx.roundRect(ix, gY, iw, gH, Math.round(4 * s));
  ctx.fill();

  const mkX = ix + Math.max(0, Math.min(1, markerLeftPct / 100)) * iw;
  ctx.fillStyle = '#ffffff';
  ctx.beginPath();
  ctx.arc(mkX, gY + gH / 2, Math.round(5.5 * s), 0, Math.PI * 2);
  ctx.fill();
  ctx.strokeStyle = '#0f172a';
  ctx.lineWidth = Math.max(1.5, 2 * s);
  ctx.stroke();

  ctx.fillStyle = '#64748b';
  ctx.font = `500 ${Math.round(9.5 * s)}px Inter, system-ui, sans-serif`;
  ctx.fillText('Low', ix, gY + Math.round(20 * s));
  ctx.fillText('Mod', ix + Math.round(iw * 0.30), gY + Math.round(20 * s));
  ctx.fillText('High', ix + Math.round(iw * 0.62), gY + Math.round(20 * s));
  ctx.textAlign = 'right';
  ctx.fillText('Danger', ix + iw, gY + Math.round(20 * s));
  ctx.textAlign = 'left';

  // 2x2 KPI boxes (Avg Depth, Peak Depth, Flooded Area, Flooded Extent)
  const kpis = [
    ['Avg Depth', avgTxt],
    ['Peak Depth', peakTxt],
    ['Flooded Area', pctTxt],
    ['Flooded Extent', areaTxt],
  ];
  const cellGap = Math.round(7 * s);
  const cellW = Math.round((iw - cellGap) / 2);
  const cellH = Math.round(42 * s);
  const gridY = gY + Math.round(29 * s);
  ctx.lineWidth = Math.max(1, s);
  for (let i = 0; i < 4; i++) {
    const col = i % 2;
    const row = Math.floor(i / 2);
    const cx = ix + col * (cellW + cellGap);
    const cy = gridY + row * (cellH + cellGap);
    ctx.fillStyle = 'rgba(241, 245, 249, 0.85)';
    ctx.beginPath();
    ctx.roundRect(cx, cy, cellW, cellH, Math.round(7 * s));
    ctx.fill();
    ctx.strokeStyle = 'rgba(15, 23, 42, 0.08)';
    ctx.stroke();
    ctx.fillStyle = '#64748b';
    ctx.font = `500 ${Math.round(9.5 * s)}px Inter, system-ui, sans-serif`;
    ctx.fillText(kpis[i][0], cx + Math.round(8 * s), cy + Math.round(15 * s));
    ctx.fillStyle = '#0f172a';
    ctx.font = `700 ${Math.round(12.5 * s)}px "JetBrains Mono", monospace`;
    ctx.fillText(kpis[i][1], cx + Math.round(8 * s), cy + Math.round(33 * s));
  }
  // Full-width Avg Rainfall bar matching the live Area Flood Index card
  const rainY = gridY + 2 * (cellH + cellGap);
  const rainH = Math.round(28 * s);
  ctx.fillStyle = 'rgba(241, 245, 249, 0.85)';
  ctx.beginPath();
  ctx.roundRect(ix, rainY, iw, rainH, Math.round(7 * s));
  ctx.fill();
  ctx.strokeStyle = 'rgba(15, 23, 42, 0.08)';
  ctx.stroke();
  ctx.fillStyle = '#64748b';
  ctx.font = `500 ${Math.round(9.5 * s)}px Inter, system-ui, sans-serif`;
  ctx.fillText('Avg Rainfall', ix + Math.round(8 * s), rainY + Math.round(18 * s));
  ctx.fillStyle = '#0f172a';
  ctx.font = `700 ${Math.round(12 * s)}px "JetBrains Mono", monospace`;
  ctx.textAlign = 'right';
  ctx.fillText(rainTxt, ix + iw - Math.round(8 * s), rainY + Math.round(18 * s));
  ctx.textAlign = 'left';

  // 3. Top-right depth legend colorbar card
  const legW = Math.round(224 * s);
  const legH = Math.round(64 * s);
  const legX = W - legW - pad;
  ctx.fillStyle = 'rgba(255, 255, 255, 0.93)';
  ctx.beginPath();
  ctx.roundRect(legX, pad, legW, legH, Math.round(10 * s));
  ctx.fill();
  ctx.strokeStyle = 'rgba(15, 23, 42, 0.12)';
  ctx.stroke();

  const barX = legX + Math.round(12 * s);
  const barY = pad + Math.round(12 * s);
  const barW = legW - Math.round(24 * s);
  const barH = Math.round(10 * s);
  const grad = ctx.createLinearGradient(barX, 0, barX + barW, 0);
  grad.addColorStop(0, '#a5f3fc');
  grad.addColorStop(0.25, '#22d3ee');
  grad.addColorStop(0.55, '#2563eb');
  grad.addColorStop(0.82, '#7c3aed');
  grad.addColorStop(1, '#4c1d95');
  ctx.fillStyle = grad;
  ctx.beginPath();
  ctx.roundRect(barX, barY, barW, barH, Math.round(4 * s));
  ctx.fill();

  const cutCm = Math.round((state.displayPrefs.depthCutoffM || 0.15) * 100);
  ctx.fillStyle = '#334155';
  ctx.font = `600 ${Math.round(10 * s)}px "JetBrains Mono", monospace`;
  ctx.fillText(`${(cutCm / 100).toFixed(2)}m`, barX, barY + Math.round(24 * s));
  ctx.fillText('0.5m', barX + Math.round(barW * 0.30), barY + Math.round(24 * s));
  ctx.fillText('1.2m', barX + Math.round(barW * 0.58), barY + Math.round(24 * s));
  ctx.fillText('2.5m+', barX + Math.round(barW * 0.83), barY + Math.round(24 * s));

  ctx.fillStyle = '#10b981';
  ctx.fillRect(barX, barY + Math.round(35 * s), Math.round(14 * s), Math.max(2, Math.round(3 * s)));
  ctx.fillStyle = '#475569';
  ctx.font = `500 ${Math.round(10 * s)}px Inter, system-ui, sans-serif`;
  ctx.fillText(`River channel (< ${cutCm} cm hidden)`, barX + Math.round(20 * s), barY + Math.round(40 * s));

  ctx.restore();
}

function toggleVideoRecording() {
  const btn = $('btn-rec');
  if (activeRecorder && activeRecorder.state === 'recording') {
    activeRecorder.stop();
    btn.classList.remove('recording');
    btn.textContent = 'Rec';
    return;
  }
  if (!map || typeof MediaRecorder === 'undefined') {
    showToast('Browser video recording is not supported in this browser.');
    return;
  }
  const mapCanvas = map.getCanvas();
  const recCanvas = document.createElement('canvas');
  recCanvas.width = mapCanvas.width || 1280;
  recCanvas.height = mapCanvas.height || 720;
  const recCtx = recCanvas.getContext('2d');
  const paintComposite = () => {
    if (!map) return;
    if (recCanvas.width !== mapCanvas.width || recCanvas.height !== mapCanvas.height) {
      recCanvas.width = mapCanvas.width || 1280;
      recCanvas.height = mapCanvas.height || 720;
    }
    // Runs synchronously inside MapLibre's 'render' event while the WebGL drawing buffer is valid
    recCtx.drawImage(mapCanvas, 0, 0, recCanvas.width, recCanvas.height);
    drawRecordingHudOverlay(recCtx, recCanvas.width, recCanvas.height);
  };
  map.on('render', paintComposite);
  map.triggerRepaint();
  const stream = recCanvas.captureStream(24);
  const candidates = [
    'video/mp4;codecs=avc1.42E01E',
    'video/mp4',
    'video/webm;codecs=vp9',
    'video/webm',
  ];
  const mime = candidates.find((m) => MediaRecorder.isTypeSupported(m)) || '';
  const isNativeMp4 = mime.startsWith('video/mp4');
  recordedChunks = [];
  try {
    activeRecorder = mime
      ? new MediaRecorder(stream, { mimeType: mime, videoBitsPerSecond: 4_500_000 })
      : new MediaRecorder(stream, { videoBitsPerSecond: 4_500_000 });
  } catch (err) {
    map.off('render', paintComposite);
    stream.getTracks().forEach((t) => t.stop());
    showToast(`Recording unavailable: ${err.message}`);
    return;
  }
  activeRecorder.ondataavailable = (e) => {
    if (e.data && e.data.size > 0) recordedChunks.push(e.data);
  };
  // Trigger MapLibre repaints at ~24 fps so 'render' composites valid WebGL frames + HUD
  activeRecRepaintTimer = setInterval(() => {
    if (map) map.triggerRepaint();
  }, 42);
  activeRecorder.onstop = async () => {
    if (map) map.off('render', paintComposite);
    if (activeRecRepaintTimer) { clearInterval(activeRecRepaintTimer); activeRecRepaintTimer = null; }
    stream.getTracks().forEach((t) => t.stop());
    const blob = new Blob(recordedChunks, { type: mime || 'video/webm' });
    recordedChunks = [];
    if (!blob.size) {
      showToast('Recording was empty; try recording for at least 2 seconds.');
      return;
    }
    const title = $('po-title')?.textContent?.trim() || 'recording';
    const slug = title.toLowerCase().replace(/[^a-z0-9]+/g, '-').replace(/^-|-$/g, '').slice(0, 28) || 'recording';
    const baseName = `arus-${slug}-${fmtMytSlug(getCurrentFrameEpochMs())}`;
    if (isNativeMp4 || state.serverConfig?.features?.allow_mp4_export === false) {
      const ext = isNativeMp4 ? 'mp4' : 'webm';
      openRecPreviewModal(blob, `${baseName}.${ext}`);
      return;
    }
    btn.disabled = true;
    btn.textContent = 'MP4…';
    try {
      const resp = await fetch(apiUrl('api/v1/export/mp4'), {
        method: 'POST',
        headers: { 'content-type': 'video/webm' },
        body: blob,
      });
      if (resp.ok) {
        const mp4Blob = await resp.blob();
        openRecPreviewModal(mp4Blob, `${baseName}.mp4`);
      } else {
        openRecPreviewModal(blob, `${baseName}.webm`);
      }
    } catch (_) {
      openRecPreviewModal(blob, `${baseName}.webm`);
    } finally {
      btn.disabled = false;
      btn.textContent = 'Rec';
    }
  };
  activeRecorder.start(250);
  btn.classList.add('recording');
  btn.textContent = 'Stop';
}

// Public Director API for declarative storyboard scripts (scripts/record_storyboard.py)
window.arusDirector = {
  isReady: () => Boolean(state.grid && state.frames.length > 0),
  isSettled: () => Boolean(state.grid && state.frames.length > 0 && map && map.loaded()),
  getState: () => ({
    runId: state.runId,
    basemap: state.basemap,
    layer: state.layer,
    frameIdx: state.frameIdx,
    frameCount: state.frames.length,
    center: state.center,
    interventions: state.interventions.length,
  }),
  flyTo: (lat, lon, zoom = 14.3, pitch = 48, bearing = -16, duration = 900) => {
    state.center = { lat, lon };
    state.cachedDem = null;
    setCustomPresetLabel(`Custom · ${lat.toFixed(4)}, ${lon.toFixed(4)}`);
    map.flyTo({ center: [lon, lat], zoom, pitch, bearing, duration });
  },
  setBasemap: (mode) => setBasemap(mode),
  setLayer: (layer) => setLayer(layer),
  setPlaying: (playing) => {
    state.playing = Boolean(playing);
    $('btn-play').textContent = state.playing ? '❚❚' : '▶';
  },
  setFrame: (idx) => {
    if (!state.frames.length) return;
    state.playing = false;
    $('btn-play').textContent = '▶';
    state.frameIdx = Math.max(0, Math.min(state.frames.length - 1, idx));
    $('scrubber').value = String(state.frameIdx);
    updateTimeReadout();
    if (state.xsecPts.length === 2) renderCrossSectionInspector();
    else if (state.selectedCell) renderHydrographInspector();
    renderFloodCanvas(true);
  },
  setScenario: (opts = {}) => {
    if (typeof opts.rainfall_mm_per_hr === 'number') state.simConfig.rainfallMmHr = opts.rainfall_mm_per_hr;
    if (typeof opts.duration_s === 'number') state.simConfig.durationS = opts.duration_s;
    if (typeof opts.wind_x_m_per_s === 'number') state.simConfig.windX = opts.wind_x_m_per_s;
    if (typeof opts.manning_n === 'number') state.simConfig.manningN = opts.manning_n;
    if (opts.hyetograph) state.simConfig.hyetograph = opts.hyetograph;
    if (opts.soil) state.simConfig.soil = opts.soil;
    if (opts.boundary) state.simConfig.boundary = opts.boundary;
    if (typeof opts.start_dry === 'boolean') state.simConfig.startDry = opts.start_dry;
    if (typeof opts.enable_evaporation === 'boolean') state.simConfig.enableEvap = opts.enable_evaporation;
    if (typeof opts.enable_drainage === 'boolean') state.simConfig.enableDrain = opts.enable_drainage;
    if (opts.tide_mode) state.simConfig.tideMode = opts.tide_mode;
    if (opts.start_iso) {
      const parsed = Date.parse(opts.start_iso.endsWith('Z') ? opts.start_iso : `${opts.start_iso}Z`);
      if (Number.isFinite(parsed)) state.startEpochMs = parsed;
    }
    if (opts.tz_label) state.tzLabel = String(opts.tz_label);
    if (typeof opts.span_hours === 'number' && Number.isFinite(opts.span_hours)) {
      state.spanHours = Math.max(0, opts.span_hours);
      renderForecastSegments();
    }
    if (typeof opts.antecedent_rain_mm === 'number' && Number.isFinite(opts.antecedent_rain_mm)) {
      state.antecedentMm = Math.max(0, Math.min(500, opts.antecedent_rain_mm));
    }
    if (Array.isArray(opts.hourly_rain_mm)) {
      state.hourlyRainMm = opts.hourly_rain_mm.map(Number).filter(Number.isFinite);
    }
    if (opts.spatial_rain_grid && typeof opts.spatial_rain_grid === 'object') {
      state.spatialRainGrid = opts.spatial_rain_grid;
    }
    if (Array.isArray(opts.hourly_tide_m)) {
      state.hourlyTideM = opts.hourly_tide_m.map(Number).filter(Number.isFinite);
    }
    if (typeof opts.drainage_mm_per_hr === 'number' && Number.isFinite(opts.drainage_mm_per_hr)) {
      state.drainageMmHr = Math.max(0, opts.drainage_mm_per_hr);
    }
    if (typeof opts.storm_drain_score === 'number' && Number.isFinite(opts.storm_drain_score)) {
      state.simConfig.stormDrainScore = Math.min(1, Math.max(0, opts.storm_drain_score));
    }
    if (typeof opts.urban_drain_mm_hr === 'number' && Number.isFinite(opts.urban_drain_mm_hr)) {
      state.simConfig.urbanDrainMmHr = Math.min(200, Math.max(0, opts.urban_drain_mm_hr));
    }
    if (Array.isArray(opts.storm_drain_grid)) {
      state.stormDrainGrid = opts.storm_drain_grid.map(v => Math.min(1, Math.max(0, Number(v) || 0)));
    } else if (opts.storm_drain_grid === null) {
      state.stormDrainGrid = null;
    }
    if (typeof opts.evaporation_mm_per_day === 'number' && Number.isFinite(opts.evaporation_mm_per_day)) {
      state.evapMmDay = Math.max(0, opts.evaporation_mm_per_day);
    }
    if (Array.isArray(opts.observed_gauges)) {
      state.observedGauges = opts.observed_gauges;
    }
    updateTimeReadout();
  },
  runSimulation: () => runSimulation(false),
  compare: () => runSimulation(true),
  fetchNwp: () => fetchLiveMultiModelNwp(),
  crossSectionLatLon: (aLat, aLon, bLat, bLon) => {
    const ca = lngLatToCell(aLon, aLat);
    const cb = lngLatToCell(bLon, bLat);
    if (!ca || !cb) return false;
    state.xsecPts = [{ col: ca.col, row: ca.row }, { col: cb.col, row: cb.row }];
    renderCrossSectionInspector();
    renderFloodCanvas(false);
    return true;
  },
  clearInspector: () => {
    $('inspector').classList.add('hidden');
    state.xsecPts = [];
    state.selectedCell = null;
    renderFloodCanvas(false);
  },
  addInterventionLatLon: (kind, points) => {
    const delta = kind === 'pond' ? -0.8 : 0.8;
    const reason = kind === 'pond' ? 'detention pond' : 'raised flood bund';
    for (const [lat, lon] of points) {
      const hit = lngLatToCell(lon, lat);
      if (!hit) continue;
      for (let dr = 0; dr <= 1; dr++) {
        for (let dc = 0; dc <= 1; dc++) {
          const c = hit.col + dc;
          const r = hit.row + dr;
          if (c < state.grid.metadata.cols && r < state.grid.metadata.rows) {
            state.interventions.push({ col: c, row: r, delta_m: delta, reason });
          }
        }
      }
    }
    updateInterventionBar();
    renderFloodCanvas(false);
  },
  clearInterventions: () => {
    state.interventions = [];
    state.baselineInterventions = [];
    state.lastBundCell = null;
    state.staticVectorsDirty = true;
    updateInterventionBar();
    renderFloodCanvas(false);
  },
  addBundLine: (points, heightM, reason) => addBundLine(points, heightM, reason),
  breachBund: (lat, lon, radiusCells) => breachBund(lat, lon, radiusCells),
  setCaption: (text) => {
    const el = $('director-caption');
    if (!text) {
      el.classList.add('hidden');
      el.textContent = '';
    } else {
      el.textContent = text;
      el.classList.remove('hidden');
    }
  },
  setPresentationMode: (enabled) => {
    document.documentElement.dataset.presentation = enabled ? 'true' : 'false';
    if (map && map.getLayer('arus-domain-outline')) {
      map.setLayoutProperty(
        'arus-domain-outline',
        'visibility',
        enabled || state.boundaryGeoJson ? 'none' : 'visible',
      );
    }
  },
  loadBoundaryByQuery: (query, opts) => loadBoundaryByQuery(query, opts),
  setCustomBoundary: (lon, lat, radiusKm, shape, runSim) =>
    setCustomBoundary(lon, lat, radiusKm, shape, runSim),
  setPublicOutlook: (cfg) => {
    const card = $('public-outlook');
    if (!cfg) {
      state.directorOutlookSet = false;
      card.classList.add('hidden');
      return;
    }
    state.directorOutlookSet = true;
    $('po-title').textContent = cfg.title || 'Flood Outlook';
    const risk = $('po-risk');
    const lvl = (cfg.risk_level || 'moderate').toLowerCase();
    risk.className = `po-risk ${lvl}`;
    risk.textContent = cfg.risk_text || lvl.toUpperCase();
    $('po-summary').textContent = cfg.summary || '';
    const spots = Array.isArray(cfg.hotspots) ? cfg.hotspots : [];
    state.outlookHotspots = spots;
    $('po-hotspots').innerHTML = spots.map((s) => {
      const cls = s.tone ? ` ${s.tone}` : '';
      return `<div class="po-spot"><span class="po-spot-name">${s.name}</span><span class="po-spot-val${cls}">${s.status}</span></div>`;
    }).join('');
    if (map && map.getSource('arus-hotspots')) {
      const features = spots
        .filter((s) => Number.isFinite(s.lat) && Number.isFinite(s.lon))
        .map((s) => ({
          type: 'Feature',
          geometry: { type: 'Point', coordinates: [s.lon, s.lat] },
          properties: {
            name: s.name || '',
            kind: s.kind || 'gauge',
            icon: 'arus-tide-steady-normal',
            color: s.tone === 'danger' ? '#e11d48' : s.tone === 'warn' ? '#d97706' : '#0284c7',
          },
        }));
      map.getSource('arus-hotspots').setData({ type: 'FeatureCollection', features });
    }
    if (cfg.footnote) $('po-foot').textContent = cfg.footnote;
    card.classList.remove('hidden');
    if (state.frames.length > 0) updateLiveHotspots(state.frameIdx);
  },
  getPrefs: () => loadUserPrefs(),
  resetPrefs: () => resetUserPrefs(),
  getServerConfig: () => state.serverConfig || null,
};

const PREFS_KEY = 'arus.studio.prefs.v1';

function loadUserPrefs() {
  try {
    const raw = window.localStorage.getItem(PREFS_KEY);
    if (!raw) return {};
    const parsed = JSON.parse(raw);
    return parsed && typeof parsed === 'object' ? parsed : {};
  } catch (_) {
    return {};
  }
}

function saveUserPrefs(patch) {
  if (document.documentElement.dataset.presentation === 'true' || state.fixedView) return;
  try {
    const merged = { ...loadUserPrefs(), ...patch };
    window.localStorage.setItem(PREFS_KEY, JSON.stringify(merged));
  } catch (_) { /* storage unavailable in private mode */ }
}

function resetUserPrefs() {
  try {
    window.localStorage.removeItem(PREFS_KEY);
  } catch (_) { /* ignore */ }
}

function setUiProfile(profile, persist = false) {
  const prev = state.profile;
  const simAllowed = state.serverConfig?.features?.allow_simulation !== false;
  state.profile = (profile === 'public' || !simAllowed) ? 'public' : 'researcher';
  document.documentElement.dataset.profile = state.profile;
  document.querySelectorAll('[data-profile]').forEach((el) => {
    el.classList.toggle('active', el.dataset.profile === state.profile);
  });
  if (state.profile === 'public') {
    clearWebGLFloodSimulate();
    if (state.tool) setTool(null);
    if (state.layer === 'diff') setLayer('depth');
    if ($('inspector')) $('inspector').classList.add('hidden');
    $('sim-dir-drawer')?.classList.add('hidden');
    if (map) {
      try { map.setTerrain(null); } catch (_) {}
      map.setMaxBounds(null);
      map.setMaxZoom(15.5);
      if (map.getZoom() > 15.5) map.setZoom(15.5);
    }
    renderSecondaryLiveOverlays(true);
    if (state.grid && state.frames.length) renderFloodCanvas(true);
    refreshAlertsAndBeacons();
  } else {
    if (map) map.setMaxZoom(17.5);
    clearLivePin();
    renderSecondaryLiveOverlays(false);
    clearFloodBeacons();
    // Switching from Live -> Simulate brings t=0 initial state, paused, without auto-solving
    if (prev === 'public' && state.frames.length) {
      state.playing = false;
      state.envelopeMode = false;
      state.frameIdx = 0;
      if ($('btn-env')) {
        $('btn-env').textContent = 'Step';
        $('btn-env').classList.remove('active');
      }
      if ($('btn-play')) $('btn-play').textContent = '▶';
      if ($('fb-play')) $('fb-play').textContent = '▶';
      if ($('scrubber')) $('scrubber').value = '0';
      updateTimeReadout();
      renderFloodCanvas(true);
    }
    refreshSavedCountBadge();
    const hasCustomSim = Boolean(state.frames.length && state.activeEngine && state.activeEngine !== 'Live · Cached');
    setSimPhase(hasCustomSim ? 'results' : 'draft');
    if (map) {
      map.setMaxBounds(null);
    }
  }
  syncDiffLayerVisibility();
  updateToolHud();
  updateLiveMetrics();
  if (persist) saveUserPrefs({ profile: state.profile });
}

// ---------- Zoom-Aware Pulsing Flood Beacons & Top-Bar Alerts ----------
let activeBeaconMarkers = [];
let cachedFloodClusters = [];
let lastAlertsComputeKey = '';
let lastBeaconRenderKey = '';
let beaconTooltipEl = null;

function severityRank(sev) {
  return sev === 'danger' ? 3 : (sev === 'warning' ? 2 : (sev === 'advisory' ? 1 : 0));
}

function severityLabel(sev) {
  return sev === 'danger' ? 'Danger' : (sev === 'warning' ? 'Warning' : 'Advisory');
}

function depthToSeverity(depthM) {
  if (depthM >= 0.60) return 'danger';
  if (depthM >= 0.30) return 'warning';
  return 'advisory';
}

function formatStateName(basinId) {
  const base = String(basinId || 'region').replace(/-(west|east|north|south)$/i, '');
  return base.replace(/(^|[-_])\w/g, (m) => m.toUpperCase()).replace(/[-_]/g, ' ');
}

function ensureBeaconTooltip() {
  if (beaconTooltipEl) return beaconTooltipEl;
  beaconTooltipEl = document.createElement('div');
  beaconTooltipEl.className = 'beacon-tooltip hidden';
  document.body.appendChild(beaconTooltipEl);
  return beaconTooltipEl;
}

function hideBeaconTooltip() {
  if (beaconTooltipEl) beaconTooltipEl.classList.add('hidden');
}

function clearFloodBeacons() {
  for (const m of activeBeaconMarkers) {
    try { m.remove(); } catch (_) {}
  }
  activeBeaconMarkers = [];
  lastBeaconRenderKey = '';
  hideBeaconTooltip();
}

function computeAllLiveFloodClusters() {
  const sources = [];
  if (state.liveOverlays.size > 0) {
    for (const [basinId, ov] of state.liveOverlays.entries()) {
      const dx_m = Number.isFinite(ov.dx_m) ? ov.dx_m : Number(ov.grid?.metadata?.dx_m);
      sources.push({ basinId, grid: ov.grid, frames: ov.frames, dx_m });
    }
  } else if (state.grid && state.frames.length) {
    sources.push({ basinId: state.liveBasinId || 'local', grid: state.grid, frames: state.frames, dx_m: Number(state.grid?.metadata?.dx_m) });
  }

  const alertBounds = Array.isArray(state.serverConfig?.alert_bounds) && state.serverConfig.alert_bounds.length === 4
    ? state.serverConfig.alert_bounds
    : null;
  // Show Warning (>= 0.30 m) and Danger (>= 0.60 m) only to avoid Advisory noise
  const minDepth = 0.30;
  const clusters = [];

  for (const src of sources) {
    const meta = src.grid?.metadata;
    const env = src.grid?.envelope;
    if (!meta || !src.frames?.length) continue;
    const cols = meta.cols;
    const rows = meta.rows;
    const [minLon, minLat, maxLon, maxLat] = meta.wgs84_bounds;
    const cellAreaKm2 = (meta.dx_m * meta.dx_m) / 1e6;
    const fIdx = Math.min(state.frameIdx, src.frames.length - 1);
    const depths = state.envelopeMode && env?.max_depth_m ? env.max_depth_m : src.frames[fIdx].depth;
    const mask = meta.active_mask;
    const visited = new Uint8Array(cols * rows);
    const queue = new Int32Array(cols * rows);

    for (let r = 0; r < rows; r++) {
      for (let c = 0; c < cols; c++) {
        const start = r * cols + c;
        if (visited[start] || !mask[start] || depths[start] < minDepth) continue;
        let head = 0;
        let tail = 0;
        queue[tail++] = start;
        visited[start] = 1;
        let sumLat = 0;
        let sumLon = 0;
        let peakDepth = 0;
        let peakLat = 0;
        let peakLon = 0;
        let count = 0;

        while (head < tail) {
          const idx = queue[head++];
          const cr = Math.floor(idx / cols);
          const cc = idx - cr * cols;
          const h = depths[idx];
          const lat = minLat + ((cr + 0.5) / rows) * (maxLat - minLat);
          const lon = minLon + ((cc + 0.5) / cols) * (maxLon - minLon);
          sumLat += lat;
          sumLon += lon;
          count++;
          if (h > peakDepth) {
            peakDepth = h;
            peakLat = lat;
            peakLon = lon;
          }
          // 8-connected BFS so diagonal river corridors stay one unified flood zone
          for (let dr = -1; dr <= 1; dr++) {
            const nr = cr + dr;
            if (nr < 0 || nr >= rows) continue;
            for (let dc = -1; dc <= 1; dc++) {
              if (dr === 0 && dc === 0) continue;
              const nc = cc + dc;
              if (nc < 0 || nc >= cols) continue;
              const n = nr * cols + nc;
              if (!visited[n] && mask[n] && depths[n] >= minDepth) {
                visited[n] = 1;
                queue[tail++] = n;
              }
            }
          }
        }

        const areaKm2 = count * cellAreaKm2;
        // Drop isolated 1-cell micro-pockets regardless of grid dx; keep real multi-cell flood zones
        if (count < 2 || (areaKm2 < 0.40 && peakDepth < 1.00)) continue;

        const cLat = peakDepth > 0 ? peakLat : sumLat / count;
        const cLon = peakDepth > 0 ? peakLon : sumLon / count;
        if (isPointCoveredByFinerLiveBasin(cLon, cLat, src.dx_m)) continue;
        if (alertBounds) {
          const [aMinLon, aMinLat, aMaxLon, aMaxLat] = alertBounds;
          if (cLon < aMinLon || cLon > aMaxLon || cLat < aMinLat || cLat > aMaxLat) continue;
        }
        const placeKey = `spot:${cLat.toFixed(2)},${cLon.toFixed(2)}`;
        const cachedPlace = state.serverAlertPlaces.get(placeKey) || readNominatimCache(placeKey);
        clusters.push({
          basinId: src.basinId,
          stateName: formatStateName(src.basinId),
          placeKey,
          placeName: cachedPlace || null,
          lat: cLat,
          lon: cLon,
          peakDepthM: peakDepth,
          areaKm2,
          severity: depthToSeverity(peakDepth),
          riverWeight: peakDepth,
          flashWeight: 0,
        });
      }
    }
  }

  // Include active 30m FF1 patches in unified CF1 live flood alerts
  if (Array.isArray(overlayState.ff1Patches) && overlayState.ff1Patches.length) {
    const targetMs = typeof getCurrentFrameEpochMs === 'function' ? getCurrentFrameEpochMs() : getClockNowMs();
    for (const p of overlayState.ff1Patches) {
      if (!Array.isArray(p.bounds) || p.bounds.length !== 4) continue;
      const [minLon, minLat, maxLon, maxLat] = p.bounds;
      const activeFr = getActiveFf1Frame(p, targetMs);
      let pk = 0;
      let peakIdx = -1;
      let wet = 0;
      let wet30 = 0;
      for (let i = 0; i < activeFr.depth2cm.length; i++) {
        const d = activeFr.depth2cm[i] * 0.02 * activeFr.scale;
        if (d > pk) {
          pk = d;
          peakIdx = i;
        }
        if (d >= 0.16) wet++;
        if (d >= 0.30) wet30++;
      }
      const areaKm2 = wet * 30 * 30 / 1e6;
      const area30Km2 = wet30 * 30 * 30 / 1e6;
      if (peakIdx < 0 || !((areaKm2 >= 0.40 && area30Km2 >= 0.25) || pk >= 1.00)) continue;
      const pRow = Math.floor(peakIdx / p.cols);
      const pCol = peakIdx - pRow * p.cols;
      const peakLat = maxLat - ((pRow + 0.5) / p.rows) * (maxLat - minLat);
      const peakLon = minLon + ((pCol + 0.5) / p.cols) * (maxLon - minLon);
      if (alertBounds) {
        const [aMinLon, aMinLat, aMaxLon, aMaxLat] = alertBounds;
        if (peakLon < aMinLon || peakLon > aMaxLon || peakLat < aMinLat || peakLat > aMaxLat) continue;
      }
      const enclosing = state.catalogBoundaries.length ? findEnclosingCatalogBoundary(peakLon, peakLat) : null;
      if (state.catalogBoundaries.length && !enclosing) continue;
      const rawName = String(p.name || 'Compound Flood Zone').replace(/\s*\[[^\]]*\]\s*$/, '').trim();
      const isInternalTile = /^(?:QPFv\d+|F1|FF1)\s+Tile\b/i.test(rawName);
      const resolvedState = enclosing ? enclosing.name : (isInternalTile ? 'Flash Flood Zone' : rawName);
      const cleanName = isInternalTile
        ? (enclosing ? `${enclosing.name} (${peakLat.toFixed(2)}°, ${peakLon.toFixed(2)}°)` : `${peakLat.toFixed(2)}°, ${peakLon.toFixed(2)}°`)
        : rawName;
      clusters.push({
        basinId: p.id,
        stateName: resolvedState,
        placeKey: `ff1:${peakLat.toFixed(2)},${peakLon.toFixed(2)}`,
        placeName: cleanName,
        lat: peakLat,
        lon: peakLon,
        peakDepthM: pk,
        areaKm2,
        severity: depthToSeverity(pk),
        riverWeight: 0,
        flashWeight: pk,
      });
    }
  }

  // Unified spatial proximity merge (<= 14 km) across F1 and 30m CF1 so adjacent tiles
  // and overlapping river/surface zones collapse into one real-world flood-zone beacon.
  clusters.sort((a, b) => (severityRank(b.severity) - severityRank(a.severity)) || (b.peakDepthM - a.peakDepthM) || (b.areaKm2 - a.areaKm2));
  const merged = [];
  for (const c of clusters) {
    const cosLat = Math.max(0.2, Math.cos((c.lat * Math.PI) / 180));
    let parent = null;
    for (const m of merged) {
      const dKm = Math.hypot((m.lat - c.lat) * 111.32, (m.lon - c.lon) * 111.32 * cosLat);
      if (dKm <= 14.0) {
        parent = m;
        break;
      }
    }
    if (!parent) {
      merged.push({ ...c });
    } else {
      parent.areaKm2 += c.areaKm2;
      parent.riverWeight = (parent.riverWeight || 0) + (c.riverWeight || 0);
      parent.flashWeight = (parent.flashWeight || 0) + (c.flashWeight || 0);
      if (c.peakDepthM > parent.peakDepthM) parent.peakDepthM = c.peakDepthM;
      if (severityRank(c.severity) > severityRank(parent.severity)) parent.severity = c.severity;
    }
  }
  return merged;
}

function driverMixLabel(item) {
  const rw = Number(item?.riverWeight || 0);
  const fw = Number(item?.flashWeight || 0);
  const tot = rw + fw;
  if (tot <= 0) return '';
  const fPct = Math.round((fw / tot) * 100);
  const rPct = 100 - fPct;
  if (fPct > 0 && rPct > 0) return `Flash ${fPct}% · River ${rPct}%`;
  return fPct > 0 ? 'Flash 100%' : 'River 100%';
}

function formatClusterLabel(item) {
  const cached = item.placeName || state.serverAlertPlaces.get(item.placeKey) || readNominatimCache(item.placeKey);
  if (cached) {
    item.placeName = cached;
    return cached;
  }
  return `${item.stateName} (${item.lat.toFixed(2)}°N, ${item.lon.toFixed(2)}°E)`;
}

let alertGeoQueueRunning = false;
async function resolveAlertPlaceNames(clusters) {
  if (alertGeoQueueRunning) return;
  const pending = clusters.filter((c) => !c.placeName && !state.serverAlertPlaces.has(c.placeKey) && !readNominatimCache(c.placeKey)).slice(0, 12);
  if (!pending.length) return;
  alertGeoQueueRunning = true;
  try {
    for (const item of pending) {
      try {
        const resp = await fetch(
          `https://nominatim.openstreetmap.org/reverse?format=json&zoom=13&lat=${item.lat.toFixed(4)}&lon=${item.lon.toFixed(4)}`,
        );
        if (resp.ok) {
          const data = await resp.json();
          const a = data?.address || {};
          const local = a.village || a.suburb || a.town || a.city || a.county || a.state_district || a.municipality;
          const st = a.state || item.stateName;
          const name = local && st && local !== st ? `${local}, ${st}` : (local || st);
          if (name) {
            writeNominatimCache(item.placeKey, name);
            for (const c of cachedFloodClusters) {
              if (c.placeKey === item.placeKey) c.placeName = name;
            }
            renderAlertsButtonAndDropdown(cachedFloodClusters);
            updateBeaconsForZoom(true);
          }
        }
      } catch (_) {}
      await new Promise((r) => setTimeout(r, 1100));
    }
  } finally {
    alertGeoQueueRunning = false;
  }
}

function renderAlertsButtonAndDropdown(clusters) {
  const btn = $('btn-alerts');
  const badge = $('alerts-badge');
  const list = $('alerts-dd-list');
  const sub = $('alerts-dd-sub');
  if (!btn || !badge || !list) return;

  const ffrAlerts = (overlayState.showFlashFlood && Array.isArray(overlayState.ffrAlerts))
    ? overlayState.ffrAlerts
    : [];
  const totalCount = clusters.length + ffrAlerts.length;

  let maxSev = 'none';
  let maxFromIbfYellow = false;
  for (const c of clusters) {
    if (severityRank(c.severity) > severityRank(maxSev)) {
      maxSev = c.severity;
      maxFromIbfYellow = false;
    }
  }
  for (const a of ffrAlerts) {
    const ibf = resolveFlashFloodIbf(a);
    const aSev = ibf.severity;
    if (severityRank(aSev) > severityRank(maxSev)) {
      maxSev = aSev;
      maxFromIbfYellow = ibf.ibfTier === 'yellow';
    }
  }
  btn.className = `btn btn-xs alert-btn ${maxSev}${maxFromIbfYellow ? ' ibf-yellow' : ''}`;
  badge.textContent = String(totalCount);
  btn.title = totalCount
    ? `${totalCount} active flood & flash-flood alert${totalCount === 1 ? '' : 's'} (max: ${severityLabel(maxSev)})`
    : 'No active Warning or Danger flood alerts';
  if (sub) {
    if (!totalCount) {
      sub.textContent = 'All clear';
    } else if (ffrAlerts.length && clusters.length) {
      sub.textContent = `${ffrAlerts.length} Flash Flood · ${clusters.length} Catchment`;
    } else if (ffrAlerts.length) {
      sub.textContent = `${ffrAlerts.length} Flash Flood Alert${ffrAlerts.length === 1 ? '' : 's'}`;
    } else {
      sub.textContent = `${clusters.length} Warning/Danger · ${state.envelopeMode ? '5-Day Peak' : 'Current'}`;
    }
  }

  list.replaceChildren();
  if (!totalCount) {
    const empty = document.createElement('div');
    empty.style.cssText = 'padding:12px;text-align:center;font-size:11.5px;color:var(--ink-3)';
    empty.textContent = 'No active Warning (≥ 30 cm), Danger (≥ 60 cm), or Flash Flood alerts.';
    list.appendChild(empty);
    return;
  }

  if (ffrAlerts.length) {
    const hdr = document.createElement('div');
    hdr.className = 'alert-section-hdr';
    hdr.textContent = `Flash Flood Risk (${ffrAlerts.length})`;
    list.appendChild(hdr);
    for (const a of ffrAlerts) {
      const ibf = resolveFlashFloodIbf(a);
      const row = document.createElement('button');
      row.type = 'button';
      row.className = 'alert-row';
      const top = document.createElement('div');
      top.className = 'alert-row-top';
      const loc = document.createElement('span');
      loc.textContent = a.label || `${a.lat.toFixed(2)}°, ${a.lon.toFixed(2)}°`;
      const pills = document.createElement('span');
      pills.className = 'alert-row-pills';
      const pill = document.createElement('span');
      pill.className = `alert-pill ibf-${ibf.ibfTier}`;
      pill.textContent = ibf.label;
      pills.appendChild(pill);
      if (ibf.hydroEscalated) {
        const hPill = document.createElement('span');
        hPill.className = 'alert-pill ibf-hydro';
        hPill.textContent = 'Hydro';
        hPill.title = 'Hydro escalated';
        pills.appendChild(hPill);
      }
      top.append(loc, pills);

      const meta = document.createElement('div');
      meta.className = 'alert-row-meta';
      meta.textContent = `${a.source === 'obs' ? 'Obs · ' : ''}Peak ${fmtRain(a.peakMmHr, 1)} · ~${Math.round(a.radiusKm)} km radius`;
      row.append(top, meta);
      row.addEventListener('click', () => {
        $('alerts-dropdown')?.classList.add('hidden');
        clearBoundaryFocus();
        if (map) {
          map.flyTo({ center: [a.lon, a.lat], zoom: 9.2, pitch: 0, bearing: 0, duration: 900 });
        }
      });
      list.appendChild(row);
    }
  }

  if (clusters.length) {
    if (ffrAlerts.length) {
      const hdr = document.createElement('div');
      hdr.className = 'alert-section-hdr';
      hdr.textContent = `Catchment Flood Zones (${clusters.length})`;
      list.appendChild(hdr);
    }
    for (const item of clusters.slice(0, 25)) {
      const row = document.createElement('button');
      row.type = 'button';
      row.className = 'alert-row';

      const top = document.createElement('div');
      top.className = 'alert-row-top';
      const loc = document.createElement('span');
      loc.textContent = formatClusterLabel(item);
      const pill = document.createElement('span');
      pill.className = `alert-pill ${item.severity}`;
      pill.textContent = severityLabel(item.severity);
      top.append(loc, pill);

      const meta = document.createElement('div');
      meta.className = 'alert-row-meta';
      const mix = driverMixLabel(item);
      meta.textContent = `${mix ? `${mix} · ` : ''}Peak ${fmtDepth(item.peakDepthM, 2)} · ${item.areaKm2.toFixed(1)} km²`;

      row.append(top, meta);
      row.addEventListener('click', () => {
        $('alerts-dropdown')?.classList.add('hidden');
        clearBoundaryFocus();
        if (map) {
          map.flyTo({ center: [item.lon, item.lat], zoom: 11.4, pitch: 0, bearing: 0, duration: 900 });
        }
      });
      list.appendChild(row);
    }
  }
}

function groupBeaconsForZoom(clusters, zoom) {
  // Level 4: Disappear once zoomed into local raster detail
  if (zoom >= 10.2) return { tier: 'hidden', beacons: [] };

  // Level 1: State-wide grouping (count), anchored on the highest flood point in that state
  if (zoom < 7.2) {
    const byState = new Map();
    for (const c of clusters) {
      let g = byState.get(c.stateName);
      if (!g) {
        g = {
          title: c.stateName,
          lat: c.lat,
          lon: c.lon,
          count: 0,
          peakDepthM: -1,
          areaKm2: 0,
          riverWeight: 0,
          flashWeight: 0,
          severity: 'advisory',
          targetZoom: 8.1,
        };
        byState.set(c.stateName, g);
      }
      g.count += 1;
      g.areaKm2 += c.areaKm2;
      g.riverWeight += c.riverWeight || 0;
      g.flashWeight += c.flashWeight || 0;
      if (c.peakDepthM > g.peakDepthM) {
        g.peakDepthM = c.peakDepthM;
        g.lat = c.lat;
        g.lon = c.lon;
      }
      if (severityRank(c.severity) > severityRank(g.severity)) g.severity = c.severity;
    }
    return {
      tier: 'state',
      beacons: Array.from(byState.values()).map((g) => ({
        title: `${g.title} (${g.count} ${g.count === 1 ? 'zone' : 'zones'})`,
        lat: g.lat,
        lon: g.lon,
        count: g.count,
        singular: false,
        peakDepthM: g.peakDepthM,
        areaKm2: g.areaKm2,
        riverWeight: g.riverWeight,
        flashWeight: g.flashWeight,
        severity: g.severity,
        targetZoom: g.count > 1 ? 8.1 : 11.4,
      })),
    };
  }

  // Level 2: District-scale spatial clustering (~30 km radius), anchored on the highest flood point
  if (zoom < 8.8) {
    const radiusDeg = 0.28;
    const groups = [];
    for (const c of clusters) {
      let matched = null;
      for (const g of groups) {
        if (g.stateName === c.stateName && Math.hypot(g.lat - c.lat, g.lon - c.lon) <= radiusDeg) {
          matched = g;
          break;
        }
      }
      if (!matched) {
        groups.push({
          stateName: c.stateName,
          placeName: c.placeName,
          lat: c.lat,
          lon: c.lon,
          count: 1,
          peakDepthM: c.peakDepthM,
          areaKm2: c.areaKm2,
          riverWeight: c.riverWeight || 0,
          flashWeight: c.flashWeight || 0,
          severity: c.severity,
        });
      } else {
        matched.count += 1;
        matched.areaKm2 += c.areaKm2;
        matched.riverWeight += c.riverWeight || 0;
        matched.flashWeight += c.flashWeight || 0;
        if (c.peakDepthM > matched.peakDepthM) {
          matched.peakDepthM = c.peakDepthM;
          matched.lat = c.lat;
          matched.lon = c.lon;
        }
        if (severityRank(c.severity) > severityRank(matched.severity)) matched.severity = c.severity;
      }
    }
    return {
      tier: 'district',
      beacons: groups.map((g) => ({
        title: g.count > 1
          ? `${g.stateName} (${g.count} zones)`
          : formatClusterLabel(g),
        lat: g.lat,
        lon: g.lon,
        count: g.count,
        singular: g.count === 1,
        peakDepthM: g.peakDepthM,
        areaKm2: g.areaKm2,
        riverWeight: g.riverWeight,
        flashWeight: g.flashWeight,
        severity: g.severity,
        targetZoom: g.count > 1 ? 9.4 : 11.4,
      })),
    };
  }

  // Level 3: Region / Local singular beacons only
  return {
    tier: 'region',
    beacons: clusters.map((c) => ({
      title: formatClusterLabel(c),
      lat: c.lat,
      lon: c.lon,
      count: 1,
      singular: true,
      peakDepthM: c.peakDepthM,
      areaKm2: c.areaKm2,
      severity: c.severity,
      riverWeight: c.riverWeight || 0,
      flashWeight: c.flashWeight || 0,
      targetZoom: 11.4,
    })),
  };
}

function updateBeaconsForZoom(force = false) {
  if (!map || state.profile !== 'public' || state.displayPrefs.showFlood === false) {
    clearFloodBeacons();
    return;
  }
  const zoom = map.getZoom();
  const { tier, beacons } = groupBeaconsForZoom(cachedFloodClusters, zoom);
  const renderKey = `${lastAlertsComputeKey}:${tier}:${beacons.length}`;
  if (!force && renderKey === lastBeaconRenderKey) return;
  clearFloodBeacons();
  lastBeaconRenderKey = renderKey;
  if (tier === 'hidden' || !beacons.length) return;

  const tip = ensureBeaconTooltip();
  for (const b of beacons) {
    const el = document.createElement('div');
    el.className = `flood-beacon ${b.severity}${b.singular ? ' singular' : ''}`;
    const ring = document.createElement('span');
    ring.className = 'flood-beacon-ring';
    const core = document.createElement('span');
    core.className = 'flood-beacon-core';
    core.textContent = b.singular ? '' : String(b.count);
    el.append(ring, core);

    el.addEventListener('mouseenter', (ev) => {
      tip.innerHTML = '';
      const strong = document.createElement('strong');
      strong.textContent = b.title;
      const line1 = document.createElement('div');
      const mix = driverMixLabel(b);
      line1.textContent = `${mix ? `${mix} · ` : ''}${severityLabel(b.severity)} · Peak ${fmtDepth(b.peakDepthM, 2)} · ${b.areaKm2.toFixed(1)} km²`;
      const line2 = document.createElement('div');
      line2.className = 'bt-sub';
      line2.textContent = 'Click to zoom in';
      tip.append(strong, line1, line2);
      tip.style.left = `${Math.min(window.innerWidth - 255, ev.clientX + 14)}px`;
      tip.style.top = `${Math.max(12, ev.clientY - 12)}px`;
      tip.classList.remove('hidden');
    });
    el.addEventListener('mousemove', (ev) => {
      tip.style.left = `${Math.min(window.innerWidth - 255, ev.clientX + 14)}px`;
      tip.style.top = `${Math.max(12, ev.clientY - 12)}px`;
    });
    el.addEventListener('mouseleave', hideBeaconTooltip);
    el.addEventListener('click', (ev) => {
      ev.stopPropagation();
      hideBeaconTooltip();
      clearBoundaryFocus();
      map.flyTo({ center: [b.lon, b.lat], zoom: b.targetZoom, pitch: 0, bearing: 0, duration: 850 });
    });

    const marker = new maplibregl.Marker({ element: el, anchor: 'center' })
      .setLngLat([b.lon, b.lat])
      .addTo(map);
    activeBeaconMarkers.push(marker);
  }
}

const clusterMemoCache = new Map();
function refreshAlertsAndBeacons() {
  if (state.profile !== 'public') return;
  const ff1Cnt = Array.isArray(overlayState.ff1Patches) ? overlayState.ff1Patches.length : 0;
  const bndCnt = Array.isArray(state.catalogBoundaries) ? state.catalogBoundaries.length : 0;
  const key = `${state.liveOverlays.size}:${ff1Cnt}:${bndCnt}:${state.runId}:${state.frameIdx}:${state.forecastHour ?? ''}:${state.envelopeMode}`;
  if (key !== lastAlertsComputeKey) {
    lastAlertsComputeKey = key;
    let clusters = clusterMemoCache.get(key);
    if (!clusters) {
      clusters = computeAllLiveFloodClusters();
      if (clusterMemoCache.size >= 128) {
        const oldest = clusterMemoCache.keys().next().value;
        if (oldest !== undefined) clusterMemoCache.delete(oldest);
      }
      clusterMemoCache.set(key, clusters);
    }
    cachedFloodClusters = clusters;
    renderAlertsButtonAndDropdown(cachedFloodClusters);
    updateBeaconsForZoom(true);
    resolveAlertPlaceNames(cachedFloodClusters);
  } else {
    updateBeaconsForZoom(false);
  }
}

let activeIncidentMarkers = [];
function renderIncidentMarkers() {
  for (const m of activeIncidentMarkers) {
    try { m.remove(); } catch (_) {}
  }
  activeIncidentMarkers = [];
  if (!map || state.displayPrefs.showMarkers === false) return;
  const markers = state.serverContext?.context?.incident_markers;
  if (!Array.isArray(markers) || !markers.length) return;
  const tip = ensureBeaconTooltip();
  for (const inc of markers) {
    if (!Number.isFinite(inc.lat) || !Number.isFinite(inc.lon)) continue;
    const el = document.createElement('div');
    el.className = 'incident-pin';
    el.textContent = `⚠ ${inc.title || 'Field Incident'}`;
    el.addEventListener('mouseenter', (ev) => {
      tip.innerHTML = '';
      const strong = document.createElement('strong');
      strong.textContent = inc.title || 'Field Incident';
      const line1 = document.createElement('div');
      line1.textContent = inc.note || 'Operator-curated field incident.';
      tip.append(strong, line1);
      tip.style.left = `${Math.min(window.innerWidth - 255, ev.clientX + 14)}px`;
      tip.style.top = `${Math.max(12, ev.clientY - 12)}px`;
      tip.classList.remove('hidden');
    });
    el.addEventListener('mouseleave', hideBeaconTooltip);
    el.addEventListener('click', (ev) => {
      ev.stopPropagation();
      hideBeaconTooltip();
      map.flyTo({ center: [inc.lon, inc.lat], zoom: 12.2, pitch: 0, bearing: 0, duration: 850 });
    });
    const m = new maplibregl.Marker({ element: el, anchor: 'center' })
      .setLngLat([inc.lon, inc.lat])
      .addTo(map);
    activeIncidentMarkers.push(m);
  }
}

// ---------- Settings Dialog & Manage Locations ----------
const CUSTOM_LOCS_KEY = 'arus.customLocations.v1';
let editingCustomLocId = null;

function loadCustomLocations() {
  try {
    const raw = localStorage.getItem(CUSTOM_LOCS_KEY);
    const parsed = raw ? JSON.parse(raw) : [];
    return Array.isArray(parsed) ? parsed : [];
  } catch (_) {
    return [];
  }
}

function saveCustomLocations(list) {
  try {
    localStorage.setItem(CUSTOM_LOCS_KEY, JSON.stringify(list));
  } catch (_) {}
}

function rebuildPresetDropdown() {
  const custom = loadCustomLocations().map((c) => ({ ...c, isServer: false }));
  PRESETS = [...SERVER_PRESETS, ...custom];
  const sel = $('preset-select');
  if (sel) {
    const prev = sel.value;
    sel.innerHTML = PRESETS.map((p) => `<option value="${p.id}">${p.name}</option>`).join('');
    const prefs = loadUserPrefs();
    const defId = prefs.default_location_id;
    const defLabel = String(prefs.last_center?.label || '').replace(/^★\s*/, '').trim().toLowerCase();
    const defMatch = PRESETS.find((p) => p.id === defId || (defLabel && p.name.toLowerCase() === defLabel));
    if (PRESETS.some((p) => p.id === prev)) sel.value = prev;
    else if (defMatch) sel.value = defMatch.id;
  }
}

function setLocFormDisabled(disabled) {
  ['loc-name', 'loc-kind', 'loc-lat', 'loc-lon', 'loc-zoom', 'loc-pitch', 'loc-bearing', 'loc-query', 'btn-loc-use-view'].forEach((id) => {
    const el = $(id);
    if (el) el.disabled = disabled;
  });
  const addBtn = $('btn-loc-add');
  if (addBtn) {
    addBtn.disabled = disabled;
    addBtn.textContent = disabled ? 'Server (Read-Only)' : (editingCustomLocId ? 'Save Changes' : '+ Add Location');
  }
}

function populateLocationForm(loc) {
  editingCustomLocId = loc.isServer ? null : loc.id;
  if ($('loc-name')) $('loc-name').value = loc.name || '';
  const isB = Boolean(loc.boundaryQuery);
  if ($('loc-kind')) {
    $('loc-kind').value = isB ? 'boundary' : 'point';
    $('loc-kind').dispatchEvent(new Event('change'));
  }
  if (isB) {
    if ($('loc-query')) $('loc-query').value = loc.boundaryQuery || '';
  } else {
    if ($('loc-lat')) $('loc-lat').value = String(loc.lat ?? '');
    if ($('loc-lon')) $('loc-lon').value = String(loc.lon ?? '');
    if ($('loc-zoom')) $('loc-zoom').value = String(loc.zoom ?? 11.5);
    if ($('loc-pitch')) $('loc-pitch').value = String(loc.pitch ?? 0);
    if ($('loc-bearing')) $('loc-bearing').value = String(loc.bearing ?? 0);
  }
  setLocFormDisabled(Boolean(loc.isServer));
}

function openAppSettingsModal(prefillCurrentView = false) {
  editingCustomLocId = null;
  setLocFormDisabled(false);
  if ($('btn-loc-add')) $('btn-loc-add').textContent = '+ Add Location';
  // Ensure Manage Locations tab is active
  document.querySelectorAll('[data-settings-tab]').forEach((b) => {
    b.classList.toggle('active', b.dataset.settingsTab === 'locations');
  });
  $('settings-pane-locations')?.classList.remove('hidden');
  $('settings-pane-general')?.classList.add('hidden');
  if (prefillCurrentView && map) {
    if ($('loc-kind')) {
      $('loc-kind').value = 'point';
      $('loc-kind').dispatchEvent(new Event('change'));
    }
    const c = map.getCenter();
    if ($('loc-lat')) $('loc-lat').value = c.lat.toFixed(4);
    if ($('loc-lon')) $('loc-lon').value = c.lng.toFixed(4);
    if ($('loc-zoom')) $('loc-zoom').value = map.getZoom().toFixed(1);
    if ($('loc-pitch')) $('loc-pitch').value = String(Math.round(map.getPitch()));
    if ($('loc-bearing')) $('loc-bearing').value = String(Math.round(map.getBearing()));
    const hint = $('coord-search')?.value?.trim() || '';
    if ($('loc-name')) {
      $('loc-name').value = hint;
      setTimeout(() => $('loc-name')?.focus(), 50);
    }
  }
  const tzSel = $('opt-timezone');
  if (tzSel) {
    const localOpt = tzSel.querySelector('option[value="local"]');
    if (localOpt) localOpt.textContent = `Browser Local (${getBrowserTimeZone()})`;
    tzSel.value = state.displayPrefs.timezone || 'local';
  }
  if ($('opt-settings-clock')) $('opt-settings-clock').value = state.displayPrefs.clock || '12h';
  rebuildPresetDropdown();
  renderManageLocationsList();
  $('app-settings-modal')?.classList.remove('hidden');
}

function addOrUpdateCustomLocation() {
  const name = $('loc-name')?.value?.trim();
  const kind = $('loc-kind')?.value || 'point';
  if (!name) {
    showToast('Enter a location name.');
    return;
  }
  const list = loadCustomLocations();
  let entry;
  if (kind === 'boundary') {
    const query = $('loc-query')?.value?.trim();
    if (!query) {
      showToast('Enter a place or administrative boundary to search.');
      return;
    }
    entry = {
      id: editingCustomLocId || `custom-${Date.now()}`,
      name,
      kind: 'boundary',
      boundaryQuery: query,
      lon: map ? Number(map.getCenter().lng.toFixed(4)) : 101.696,
      lat: map ? Number(map.getCenter().lat.toFixed(4)) : 3.149,
      zoom: 9.5,
      pitch: 0,
      bearing: 0,
    };
  } else {
    const lat = parseFloat($('loc-lat')?.value);
    const lon = parseFloat($('loc-lon')?.value);
    const zoom = parseFloat($('loc-zoom')?.value || '11.5');
    const pitch = parseFloat($('loc-pitch')?.value || '0');
    const bearing = parseFloat($('loc-bearing')?.value || '0');
    if (!Number.isFinite(lat) || !Number.isFinite(lon) || lat < -85 || lat > 85 || lon < -180 || lon > 180) {
      showToast('Enter valid latitude (-85..85) and longitude (-180..180), or click Use View.');
      return;
    }
    entry = {
      id: editingCustomLocId || `custom-${Date.now()}`,
      name,
      kind: 'point',
      lat: Number(lat.toFixed(5)),
      lon: Number(lon.toFixed(5)),
      zoom: Number(Math.min(18, Math.max(3, Number.isFinite(zoom) ? zoom : 11.5)).toFixed(2)),
      pitch: Number(Math.min(60, Math.max(0, Number.isFinite(pitch) ? pitch : 0)).toFixed(1)),
      bearing: Number(Math.min(180, Math.max(-180, Number.isFinite(bearing) ? bearing : 0)).toFixed(1)),
      boundaryQuery: null,
    };
  }
  const idx = list.findIndex((x) => x.id === entry.id);
  if (idx >= 0) list[idx] = entry;
  else list.push(entry);
  saveCustomLocations(list);
  editingCustomLocId = null;
  if ($('loc-name')) $('loc-name').value = '';
  if ($('loc-query')) $('loc-query').value = '';
  if ($('btn-loc-add')) $('btn-loc-add').textContent = '+ Add Location';
  rebuildPresetDropdown();
  renderManageLocationsList();
  showToast(`Saved location "${name}".`);
}

function setDefaultLocation(loc) {
  saveUserPrefs({
    default_location_id: loc.id,
    last_center: {
      lat: loc.lat,
      lon: loc.lon,
      zoom: loc.zoom || 10.2,
      pitch: Number.isFinite(loc.pitch) ? loc.pitch : 0,
      bearing: Number.isFinite(loc.bearing) ? loc.bearing : 0,
      label: loc.name,
      boundaryQuery: loc.boundaryQuery || null,
    },
  });
  renderManageLocationsList();
  showToast(`Set "${loc.name}" as your default startup view.`);
}

function renderManageLocationsList() {
  const listEl = $('loc-list');
  if (!listEl) return;
  const prefs = loadUserPrefs();
  const activeDefId = prefs.default_location_id || (SERVER_PRESETS[0]?.id || 'default');
  listEl.replaceChildren();

  for (const loc of PRESETS) {
    const row = document.createElement('div');
    row.className = 'saved-sim-row';

    const starBtn = document.createElement('button');
    starBtn.type = 'button';
    const isDef = loc.id === activeDefId;
    starBtn.className = `btn btn-xs loc-star-btn${isDef ? ' active' : ''}`;
    starBtn.textContent = isDef ? '★' : '☆';
    starBtn.title = isDef ? 'Default startup view' : 'Set as default startup view';
    starBtn.addEventListener('click', () => setDefaultLocation(loc));

    const info = document.createElement('div');
    info.className = 'saved-sim-info';
    info.style.cursor = 'pointer';
    info.title = loc.isServer ? 'Click to view details (read-only)' : 'Click to edit details';
    info.addEventListener('click', () => {
      populateLocationForm(loc);
    });

    const title = document.createElement('div');
    title.className = 'saved-sim-title';
    const badge = document.createElement('span');
    badge.className = `saved-sim-badge ${loc.isServer ? 'cfg' : 'sim'}`;
    badge.textContent = loc.isServer ? 'Server' : 'Custom';
    const nameSpan = document.createElement('span');
    nameSpan.textContent = loc.name;
    title.append(badge, nameSpan);

    const meta = document.createElement('div');
    meta.className = 'saved-sim-meta';
    meta.textContent = loc.boundaryQuery
      ? `Boundary: ${loc.boundaryQuery}`
      : `${Number(loc.lat).toFixed(3)}°, ${Number(loc.lon).toFixed(3)}° · z${Number(loc.zoom).toFixed(1)} · pitch ${Math.round(loc.pitch || 0)}° · bearing ${Math.round(loc.bearing || 0)}°`;
    info.append(title, meta);

    const actions = document.createElement('div');
    actions.className = 'saved-sim-actions';
    if (!loc.isServer) {
      const editBtn = document.createElement('button');
      editBtn.type = 'button';
      editBtn.className = 'btn btn-xs';
      editBtn.textContent = 'Edit';
      editBtn.addEventListener('click', (ev) => {
        ev.stopPropagation();
        populateLocationForm(loc);
      });
      const delBtn = document.createElement('button');
      delBtn.type = 'button';
      delBtn.className = 'btn btn-xs';
      delBtn.textContent = 'Delete';
      delBtn.addEventListener('click', (ev) => {
        ev.stopPropagation();
        const next = loadCustomLocations().filter((x) => x.id !== loc.id);
        saveCustomLocations(next);
        if (activeDefId === loc.id) saveUserPrefs({ default_location_id: null, last_center: null });
        if (editingCustomLocId === loc.id) {
          editingCustomLocId = null;
          setLocFormDisabled(false);
        }
        rebuildPresetDropdown();
        renderManageLocationsList();
      });
      actions.append(editBtn, delBtn);
    }

    row.append(starBtn, info, actions);
    listEl.appendChild(row);
  }
}

// ---------- IndexedDB Saved Configs & Completed Simulations ----------
const SAVED_DB_NAME = 'arus-saved-sims-v1';
const SAVED_STORE = 'items';

function openSavedDb() {
  return new Promise((resolve, reject) => {
    if (typeof indexedDB === 'undefined') {
      reject(new Error('IndexedDB unavailable in this browser'));
      return;
    }
    const req = indexedDB.open(SAVED_DB_NAME, 1);
    req.onupgradeneeded = () => {
      const db = req.result;
      if (!db.objectStoreNames.contains(SAVED_STORE)) {
        db.createObjectStore(SAVED_STORE, { keyPath: 'id' });
      }
    };
    req.onsuccess = () => resolve(req.result);
    req.onerror = () => reject(req.error || new Error('Failed to open IndexedDB'));
  });
}

async function idbAllSaved() {
  const db = await openSavedDb();
  return new Promise((resolve, reject) => {
    const tx = db.transaction(SAVED_STORE, 'readonly');
    const req = tx.objectStore(SAVED_STORE).getAll();
    req.onsuccess = () => {
      const items = (req.result || []).sort((a, b) => (b.createdAt || 0) - (a.createdAt || 0));
      resolve(items);
    };
    req.onerror = () => reject(req.error);
  });
}

async function idbPutSaved(item) {
  const db = await openSavedDb();
  return new Promise((resolve, reject) => {
    const tx = db.transaction(SAVED_STORE, 'readwrite');
    tx.objectStore(SAVED_STORE).put(item);
    tx.oncomplete = () => resolve();
    tx.onerror = () => reject(tx.error);
  });
}

async function idbGetSaved(id) {
  const db = await openSavedDb();
  return new Promise((resolve, reject) => {
    const tx = db.transaction(SAVED_STORE, 'readonly');
    const req = tx.objectStore(SAVED_STORE).get(id);
    req.onsuccess = () => resolve(req.result || null);
    req.onerror = () => reject(req.error);
  });
}

async function idbDeleteSaved(id) {
  const db = await openSavedDb();
  return new Promise((resolve, reject) => {
    const tx = db.transaction(SAVED_STORE, 'readwrite');
    tx.objectStore(SAVED_STORE).delete(id);
    tx.oncomplete = () => resolve();
    tx.onerror = () => reject(tx.error);
  });
}

const SIM_DIR_DB_NAME = 'arus-sim-dir-v2';
const SIM_DIR_META_STORE = 'runs_meta';
const SIM_DIR_BLOB_STORE = 'runs_blob';
const SIM_DIR_MAX_UNPINNED = 25;

function openSimDirDb() {
  return new Promise((resolve, reject) => {
    if (typeof indexedDB === 'undefined') {
      reject(new Error('IndexedDB unavailable in this browser'));
      return;
    }
    const req = indexedDB.open(SIM_DIR_DB_NAME, 1);
    req.onupgradeneeded = () => {
      const db = req.result;
      if (!db.objectStoreNames.contains(SIM_DIR_META_STORE)) {
        db.createObjectStore(SIM_DIR_META_STORE, { keyPath: 'id' });
      }
      if (!db.objectStoreNames.contains(SIM_DIR_BLOB_STORE)) {
        db.createObjectStore(SIM_DIR_BLOB_STORE, { keyPath: 'id' });
      }
    };
    req.onsuccess = () => resolve(req.result);
    req.onerror = () => reject(req.error || new Error('Failed to open Simulation Directory DB'));
  });
}

async function idbAllRunMeta() {
  const db = await openSimDirDb();
  return new Promise((resolve, reject) => {
    const tx = db.transaction(SIM_DIR_META_STORE, 'readonly');
    const req = tx.objectStore(SIM_DIR_META_STORE).getAll();
    req.onsuccess = () => {
      const items = (req.result || []).sort((a, b) => (b.createdAt || 0) - (a.createdAt || 0));
      resolve(items);
    };
    req.onerror = () => reject(req.error);
  });
}

async function idbPutRun(meta, blob = null) {
  const db = await openSimDirDb();
  return new Promise((resolve, reject) => {
    const stores = blob ? [SIM_DIR_META_STORE, SIM_DIR_BLOB_STORE] : [SIM_DIR_META_STORE];
    const tx = db.transaction(stores, 'readwrite');
    tx.objectStore(SIM_DIR_META_STORE).put(meta);
    if (blob) tx.objectStore(SIM_DIR_BLOB_STORE).put(blob);
    tx.oncomplete = () => resolve();
    tx.onerror = () => reject(tx.error);
    tx.onabort = () => reject(tx.error || new Error('Transaction aborted'));
  });
}

async function idbGetRunBlob(id) {
  const db = await openSimDirDb();
  return new Promise((resolve, reject) => {
    const tx = db.transaction(SIM_DIR_BLOB_STORE, 'readonly');
    const req = tx.objectStore(SIM_DIR_BLOB_STORE).get(id);
    req.onsuccess = () => resolve(req.result || null);
    req.onerror = () => reject(req.error);
  });
}

async function idbDeleteRun(id) {
  const db = await openSimDirDb();
  return new Promise((resolve, reject) => {
    const tx = db.transaction([SIM_DIR_META_STORE, SIM_DIR_BLOB_STORE], 'readwrite');
    tx.objectStore(SIM_DIR_META_STORE).delete(id);
    tx.objectStore(SIM_DIR_BLOB_STORE).delete(id);
    tx.oncomplete = () => resolve();
    tx.onerror = () => reject(tx.error);
    tx.onabort = () => reject(tx.error || new Error('Transaction aborted'));
  });
}

async function idbEnforceSimDirLru() {
  try {
    const all = await idbAllRunMeta();
    const unpinned = all.filter((x) => !x.pinned);
    if (unpinned.length <= SIM_DIR_MAX_UNPINNED) return;
    const toEvict = unpinned.slice(SIM_DIR_MAX_UNPINNED);
    for (const old of toEvict) {
      await idbDeleteRun(old.id);
    }
  } catch (_) {}
}

function startCleanSimDraft() {
  state.draftParentRunId = null;
  state.draftParentSeq = null;
  state.interventions = [];
  state.baselineInterventions = [];
  state.observedGauges = [];
  state.diffData = null;
  state.uploadedDem = null;
  state.lastBundCell = null;
  state.xsecPts = [];
  state.selectedCell = null;
  state.staticVectorsDirty = true;
  clearWebGLFloodSimulate();
  if (map) map.setMaxBounds(null);
  syncDiffLayerVisibility();
  updateInterventionBar();
  updateFloodPinBar();
  renderFloodCanvas(true);
  setSimPhase('draft');
  showToast('Started a clean simulation draft.');
}

function computeRunSummaryMetrics(grid) {
  const meta = grid?.metadata;
  const env = grid?.envelope;
  if (!meta || !env?.max_depth_m) {
    return { peakDepthM: 0, floodedPct: 0, floodedKm2: 0, gridDims: '—' };
  }
  const cut = state.displayPrefs.depthCutoffM || 0.08;
  const cellKm2 = (meta.dx_m * meta.dx_m) / 1_000_000;
  let active = 0;
  let wet = 0;
  let peak = 0;
  for (let i = 0; i < env.max_depth_m.length; i++) {
    if (!meta.active_mask[i]) continue;
    active++;
    const h = env.max_depth_m[i] || 0;
    if (h > peak) peak = h;
    if (h >= cut) wet++;
  }
  return {
    peakDepthM: peak,
    floodedPct: active > 0 ? Math.round((wet / active) * 100) : 0,
    floodedKm2: wet * cellKm2,
    gridDims: `${meta.cols}×${meta.rows} · ${Math.round(meta.dx_m)}m`,
  };
}

async function autoSaveCompletedRun() {
  if (!state.grid || !state.lastFramesBuf || !state.frames.length) return;
  try {
    const existing = await idbAllRunMeta();
    const nextSeq = existing.reduce((mx, x) => Math.max(mx, Number(x.seq) || 0), 0) + 1;
    const locLabel = $('preset-select')?.selectedOptions?.[0]?.textContent?.trim()
      || `${state.center.lat.toFixed(2)}°, ${state.center.lon.toFixed(2)}°`;
    const id = `run-${Date.now()}-${Math.random().toString(36).slice(2, 7)}`;
    const bufCopy = state.lastFramesBuf.slice(0);
    const summary = computeRunSummaryMetrics(state.grid);
    const meta = {
      id,
      seq: nextSeq,
      kind: 'simulation',
      name: `${locLabel} · #${nextSeq}`,
      parentRunId: state.draftParentRunId || null,
      parentSeq: state.draftParentSeq || null,
      pinned: false,
      createdAt: Date.now(),
      sizeBytes: bufCopy.byteLength + JSON.stringify(state.grid).length,
      config: {
        center: { lat: state.center.lat, lon: state.center.lon },
        zoom: map ? map.getZoom() : state.initZoom,
        simConfig: { ...state.simConfig },
        interventions: state.interventions.map((x) => ({ ...x })),
        baselineInterventions: state.baselineInterventions.map((x) => ({ ...x })),
        antecedentMm: state.antecedentMm,
        observedGauges: state.observedGauges.map((x) => ({ ...x })),
        boundaryGeoJson: state.boundaryGeoJson || null,
        boundaryName: state.activeBoundaryName || null,
      },
      summary: {
        ...summary,
        engine: state.activeEngine || 'Solved',
        editCount: state.interventions.length,
        massOk: state.grid?.budget_assessment?.passed !== false,
      },
    };
    const blob = {
      id,
      grid: state.grid,
      framesBuf: bufCopy,
      runId: state.runId || id,
      engine: state.activeEngine || 'Solved',
    };
    await idbPutRun(meta, blob);
    await idbEnforceSimDirLru();
    state.activeRunId = id;
    state.activeRunSeq = nextSeq;
    state.draftParentRunId = null;
    state.draftParentSeq = null;
    await refreshSavedCountBadge();
    if (!$('sim-dir-drawer')?.classList.contains('hidden')) {
      await renderSimDirList();
    }
  } catch (_) {}
}

async function saveDraftConfigToDir() {
  try {
    const existing = await idbAllRunMeta();
    const nextSeq = existing.reduce((mx, x) => Math.max(mx, Number(x.seq) || 0), 0) + 1;
    const locLabel = $('preset-select')?.selectedOptions?.[0]?.textContent?.trim()
      || `${state.center.lat.toFixed(2)}°, ${state.center.lon.toFixed(2)}°`;
    const id = `cfg-${Date.now()}-${Math.random().toString(36).slice(2, 7)}`;
    const meta = {
      id,
      seq: nextSeq,
      kind: 'config',
      name: `${locLabel} Draft · #${nextSeq}`,
      parentRunId: state.draftParentRunId || null,
      parentSeq: state.draftParentSeq || null,
      pinned: true,
      createdAt: Date.now(),
      sizeBytes: 2048,
      config: {
        center: { lat: state.center.lat, lon: state.center.lon },
        zoom: map ? map.getZoom() : state.initZoom,
        simConfig: { ...state.simConfig },
        interventions: state.interventions.map((x) => ({ ...x })),
        baselineInterventions: state.baselineInterventions.map((x) => ({ ...x })),
        antecedentMm: state.antecedentMm,
        observedGauges: state.observedGauges.map((x) => ({ ...x })),
        boundaryGeoJson: state.boundaryGeoJson || null,
        boundaryName: state.activeBoundaryName || null,
      },
      summary: {
        peakDepthM: 0,
        floodedPct: 0,
        floodedKm2: 0,
        gridDims: 'Draft',
        engine: 'Config',
        editCount: state.interventions.length,
        massOk: true,
      },
    };
    await idbPutRun(meta, null);
    await refreshSavedCountBadge();
    await renderSimDirList();
    showToast(`Saved draft "${meta.name}".`);
  } catch (err) {
    showToast(`Save draft failed: ${err && err.message ? err.message : String(err)}`);
  }
}

async function openSimDirRun(meta) {
  if (!meta) return;
  try {
    const cfg = meta.config || {};
    if (cfg.simConfig) Object.assign(state.simConfig, cfg.simConfig);
    if (cfg.center) state.center = { lat: cfg.center.lat, lon: cfg.center.lon };
    state.interventions = Array.isArray(cfg.interventions) ? cfg.interventions.map((x) => ({ ...x })) : [];
    state.baselineInterventions = Array.isArray(cfg.baselineInterventions) ? cfg.baselineInterventions.map((x) => ({ ...x })) : [];
    if (typeof cfg.antecedentMm === 'number') state.antecedentMm = cfg.antecedentMm;
    if (Array.isArray(cfg.observedGauges)) state.observedGauges = cfg.observedGauges.map((x) => ({ ...x }));
    state.diffData = null;
    syncDiffLayerVisibility();
    if (state.layer === 'diff') setLayer('depth');
    if (cfg.boundaryGeoJson) {
      state.activeBoundaryName = cfg.boundaryName || null;
      await applyBoundaryGeometry(cfg.boundaryGeoJson, false, { fitView: false });
    } else {
      clearBoundaryFocus();
    }
    updateInterventionBar();
    updateFloodPinBar();
    if (map && cfg.center) {
      map.flyTo({ center: [cfg.center.lon, cfg.center.lat], zoom: cfg.zoom || 12.2, duration: 600 });
    }
    if (meta.kind === 'simulation') {
      const blob = await idbGetRunBlob(meta.id);
      if (blob?.grid && blob?.framesBuf) {
        const frames = decodeFramesBin(blob.framesBuf);
        if (frames.length) {
          state.frameRasterCache.clear();
          state.playing = false;
          state.activeRunId = meta.id;
          state.activeRunSeq = meta.seq;
          applyLoadedSimulation(blob.grid, frames, blob.runId || meta.id, `${blob.engine || 'Saved'} · #${meta.seq}`, blob.framesBuf);
          setSimPhase('results');
          if (window.innerWidth < 1440) $('sim-dir-drawer')?.classList.add('hidden');
          await renderSimDirList();
          showToast(`Opened #${meta.seq} "${meta.name}" instantly.`);
          return;
        }
      }
    }
    state.activeRunId = null;
    state.activeRunSeq = null;
    state.staticVectorsDirty = true;
    renderFloodCanvas(false);
    setSimPhase('draft');
    if (window.innerWidth < 1440) $('sim-dir-drawer')?.classList.add('hidden');
    showToast(`Loaded draft "${meta.name}" — click Run Simulation when ready.`);
  } catch (err) {
    showToast(`Open failed: ${err && err.message ? err.message : String(err)}`);
  }
}

async function forkSimDirRun(meta) {
  if (!meta) return;
  const cfg = meta.config || {};
  if (cfg.simConfig) Object.assign(state.simConfig, cfg.simConfig);
  if (cfg.center) state.center = { lat: cfg.center.lat, lon: cfg.center.lon };
  state.interventions = Array.isArray(cfg.interventions) ? cfg.interventions.map((x) => ({ ...x })) : [];
  state.baselineInterventions = Array.isArray(cfg.baselineInterventions) ? cfg.baselineInterventions.map((x) => ({ ...x })) : [];
  state.observedGauges = Array.isArray(cfg.observedGauges) ? cfg.observedGauges.map((x) => ({ ...x })) : [];
  state.activeRunId = null;
  state.activeRunSeq = null;
  state.draftParentRunId = meta.id;
  state.draftParentSeq = meta.seq;
  state.diffData = null;
  state.xsecPts = [];
  state.selectedCell = null;
  state.lastBundCell = null;
  state.uploadedDem = null;
  syncDiffLayerVisibility();
  if (state.layer === 'diff') setLayer('depth');
  if (cfg.boundaryGeoJson) {
    state.activeBoundaryName = cfg.boundaryName || null;
    await applyBoundaryGeometry(cfg.boundaryGeoJson, false, { fitView: false });
  } else {
    clearBoundaryFocus();
  }
  if (map && cfg.center) {
    map.flyTo({ center: [cfg.center.lon, cfg.center.lat], zoom: cfg.zoom || 12.2, duration: 600 });
  }
  state.staticVectorsDirty = true;
  updateInterventionBar();
  updateFloodPinBar();
  renderFloodCanvas(false);
  setSimPhase('draft');
  $('sim-dir-drawer')?.classList.add('hidden');
  showToast(`Forked #${meta.seq} into new draft — edit and click Run Simulation.`);
}

async function compareWithSimDirRun(otherMeta) {
  if (!otherMeta || otherMeta.kind !== 'simulation') return;
  if (!state.grid?.envelope?.max_depth_m || state.simPhase !== 'results') {
    showToast('Open a completed run first, then click Compare on another run.');
    return;
  }
  const otherBlob = await idbGetRunBlob(otherMeta.id);
  const curMeta = state.grid.metadata;
  const othMeta = otherBlob?.grid?.metadata;
  const curPeak = state.grid.envelope.max_depth_m;
  const othPeak = otherBlob?.grid?.envelope?.max_depth_m;
  if (!othMeta || !othPeak) {
    showToast('Selected run has no stored depth envelope.');
    return;
  }
  const sameGrid = curMeta.cols === othMeta.cols && curMeta.rows === othMeta.rows
    && curMeta.wgs84_bounds.every((v, i) => Math.abs(v - othMeta.wgs84_bounds[i]) < 1e-4);
  if (!sameGrid) {
    showToast('Cannot diff runs with different basin extents — fork a run to compare on the same grid.');
    return;
  }
  const delta = new Float32Array(curPeak.length);
  let improved = 0;
  let worsened = 0;
  let maxRed = 0;
  let maxWors = 0;
  for (let i = 0; i < curPeak.length; i++) {
    if (!curMeta.active_mask[i]) continue;
    const d = (curPeak[i] || 0) - (othPeak[i] || 0);
    delta[i] = d;
    if (d <= -0.015) {
      improved++;
      if (-d > maxRed) maxRed = -d;
    } else if (d >= 0.015) {
      worsened++;
      if (d > maxWors) maxWors = d;
    }
  }
  state.diffData = {
    delta_max_depth_m: delta,
    improved_cells: improved,
    max_reduction_m: maxRed,
    worsened_cells: worsened,
    max_worsening_m: maxWors,
    conservation_valid: true,
    earthwork: { fill_volume_m3: 0 },
  };
  state.frameRasterCache.clear();
  setLayer('diff');
  if ($('inspector')) {
    $('inspector').classList.remove('hidden');
    $('inspector-svg')?.classList.add('hidden');
    $('inspector-title').textContent = `Δh Diff: #${state.activeRunSeq || '?'} vs #${otherMeta.seq}`;
    $('inspector-stats').innerHTML = `
      <div class="mini-stat"><div class="mini-k">Protected</div><div class="mini-v good">${improved} cells (−${fmtDepth(maxRed, 2)})</div></div>
      <div class="mini-stat"><div class="mini-k">Worsened</div><div class="mini-v bad">${worsened} cells (+${fmtDepth(maxWors, 2)})</div></div>
    `;
  }
  if (window.innerWidth < 1440) $('sim-dir-drawer')?.classList.add('hidden');
  showToast(`Client-side Δh Diff computed: #${state.activeRunSeq || '?'} vs #${otherMeta.seq}.`);
}

async function renderSimDirList() {
  const listEl = $('sim-dir-list');
  const sumEl = $('sim-dir-summary');
  if (!listEl) return;
  try {
    const all = await idbAllRunMeta();
    const filter = state.simDirFilter || 'all';
    const items = filter === 'pinned' ? all.filter((x) => x.pinned) : all;
    const totalBytes = all.reduce((acc, x) => acc + (x.sizeBytes || 0), 0);
    if (sumEl) {
      sumEl.textContent = `${all.length} run${all.length === 1 ? '' : 's'} (${(totalBytes / 1_048_576).toFixed(1)} MB) · Auto-saved locally`;
    }
    listEl.replaceChildren();
    if (!items.length) {
      const empty = document.createElement('div');
      empty.style.cssText = 'font-size:12px;color:var(--ink-3);padding:12px 4px;line-height:1.45';
      empty.textContent = filter === 'pinned'
        ? 'No pinned runs yet. Star any run to protect it from auto-cleanup.'
        : 'No simulations yet. Configure a draft and click Run Simulation — completed runs auto-save here.';
      listEl.appendChild(empty);
      return;
    }
    for (const meta of items) {
      const card = document.createElement('div');
      card.className = `sim-dir-card${meta.id === state.activeRunId ? ' active' : ''}`;
      card.addEventListener('click', () => openSimDirRun(meta));

      const head = document.createElement('div');
      head.className = 'sim-dir-head';
      const tw = document.createElement('div');
      tw.className = 'sim-dir-title-wrap';
      const seq = document.createElement('span');
      seq.className = `sim-dir-seq${meta.kind === 'config' ? ' cfg' : ''}`;
      seq.textContent = meta.kind === 'config' ? `CFG #${meta.seq}` : `#${meta.seq}`;
      const nm = document.createElement('span');
      nm.className = 'sim-dir-name';
      nm.textContent = meta.name || `Run #${meta.seq}`;
      nm.title = nm.textContent;
      tw.append(seq, nm);

      const pinBtn = document.createElement('button');
      pinBtn.type = 'button';
      pinBtn.className = `btn btn-xs loc-star-btn${meta.pinned ? ' active' : ''}`;
      pinBtn.textContent = meta.pinned ? '★' : '☆';
      pinBtn.title = meta.pinned ? 'Unpin run' : 'Pin run (keep forever)';
      pinBtn.addEventListener('click', async (ev) => {
        ev.stopPropagation();
        meta.pinned = !meta.pinned;
        await idbPutRun(meta, null);
        await renderSimDirList();
      });
      head.append(tw, pinBtn);
      card.appendChild(head);

      if (meta.parentSeq) {
        const fk = document.createElement('div');
        fk.className = 'sim-dir-fork';
        fk.textContent = `↳ forked from #${meta.parentSeq}`;
        card.appendChild(fk);
      }

      const chips = document.createElement('div');
      chips.className = 'sim-dir-chips';
      const s = meta.summary || {};
      if (meta.kind === 'simulation') {
        const c1 = document.createElement('span');
        c1.className = 'sim-dir-chip';
        c1.textContent = `Peak ${fmtDepth(s.peakDepthM || 0, 2)}`;
        const c2 = document.createElement('span');
        c2.className = 'sim-dir-chip';
        c2.textContent = fmtArea(s.floodedKm2 || 0, 1);
        chips.append(c1, c2);
      }
      if (s.editCount > 0) {
        const c3 = document.createElement('span');
        c3.className = 'sim-dir-chip';
        c3.textContent = `${s.editCount} bund cells`;
        chips.appendChild(c3);
      }
      const cTime = document.createElement('span');
      cTime.className = 'sim-dir-chip';
      cTime.textContent = new Date(meta.createdAt || Date.now()).toLocaleTimeString([], { hour: '2-digit', minute: '2-digit' });
      chips.appendChild(cTime);
      card.appendChild(chips);

      const acts = document.createElement('div');
      acts.className = 'sim-dir-actions';
      const forkBtn = document.createElement('button');
      forkBtn.type = 'button';
      forkBtn.className = 'btn btn-xs';
      forkBtn.textContent = 'Fork';
      forkBtn.addEventListener('click', (ev) => {
        ev.stopPropagation();
        forkSimDirRun(meta);
      });
      acts.appendChild(forkBtn);

      if (meta.kind === 'simulation' && meta.id !== state.activeRunId && state.simPhase === 'results') {
        const cmpBtn = document.createElement('button');
        cmpBtn.type = 'button';
        cmpBtn.className = 'btn btn-xs';
        cmpBtn.textContent = 'Compare Δh';
        cmpBtn.addEventListener('click', (ev) => {
          ev.stopPropagation();
          compareWithSimDirRun(meta);
        });
        acts.appendChild(cmpBtn);
      }

      const renBtn = document.createElement('button');
      renBtn.type = 'button';
      renBtn.className = 'btn btn-xs';
      renBtn.textContent = 'Rename';
      renBtn.addEventListener('click', async (ev) => {
        ev.stopPropagation();
        const nextName = window.prompt('Rename simulation:', meta.name || '');
        if (nextName && nextName.trim()) {
          meta.name = nextName.trim();
          await idbPutRun(meta, null);
          await renderSimDirList();
        }
      });
      acts.appendChild(renBtn);

      const delBtn = document.createElement('button');
      delBtn.type = 'button';
      delBtn.className = 'btn btn-xs';
      delBtn.textContent = 'Delete';
      delBtn.addEventListener('click', async (ev) => {
        ev.stopPropagation();
        await idbDeleteRun(meta.id);
        if (state.activeRunId === meta.id) {
          state.activeRunId = null;
          state.activeRunSeq = null;
        }
        await refreshSavedCountBadge();
        await renderSimDirList();
      });
      acts.appendChild(delBtn);

      card.appendChild(acts);
      listEl.appendChild(card);
    }
  } catch (err) {
    listEl.textContent = `Could not read local runs: ${err && err.message ? err.message : String(err)}`;
  }
}

async function refreshSavedCountBadge() {
  try {
    const items = await idbAllRunMeta();
    const btn = $('btn-saved-sims');
    if (btn) btn.textContent = `Runs (${items.length})`;
  } catch (_) {}
}

async function openSavedSimsModal() {
  const dir = $('sim-dir-drawer');
  if (!dir) return;
  const opening = dir.classList.contains('hidden');
  dir.classList.toggle('hidden', !opening);
  if (opening) await renderSimDirList();
}

async function saveCurrentToIdb(kind) {
  try {
    const c = map ? map.getCenter() : { lat: state.center.lat, lng: state.center.lon };
    const z = map ? map.getZoom() : state.initZoom;
    const rawName = $('save-sim-name')?.value?.trim();
    const locLabel = $('coord-search')?.value?.trim()
      || $('preset-select')?.selectedOptions?.[0]?.textContent?.trim()
      || `${c.lat.toFixed(3)}, ${c.lng.toFixed(3)}`;
    const horizon = state.simConfig.horizon || '5d';
    const name = rawName || `${locLabel} · ${horizon} (${kind === 'simulation' ? 'Result' : 'Config'})`;

    const item = {
      id: `sim-${Date.now()}-${Math.random().toString(36).slice(2, 7)}`,
      kind,
      name,
      createdAt: Date.now(),
      config: {
        center: { lat: Number(c.lat.toFixed(5)), lon: Number(c.lng.toFixed(5)) },
        zoom: Number(z.toFixed(2)),
        simConfig: { ...state.simConfig },
        interventions: JSON.parse(JSON.stringify(state.interventions || [])),
        baselineInterventions: JSON.parse(JSON.stringify(state.baselineInterventions || [])),
        antecedentMm: state.antecedentMm || 0,
        observedGauges: JSON.parse(JSON.stringify(state.observedGauges || [])),
      },
      sizeBytes: 0,
    };

    if (kind === 'simulation') {
      if (!state.grid || !state.lastFramesBuf || !state.frames.length) {
        showToast('No simulation result loaded yet. Click Run Simulation first.');
        return;
      }
      const bufCopy = state.lastFramesBuf.slice(0);
      item.result = {
        grid: JSON.parse(JSON.stringify(state.grid)),
        framesBuf: bufCopy,
        runId: state.runId || item.id,
        engine: state.activeEngine || 'Saved',
      };
      item.sizeBytes = bufCopy.byteLength + JSON.stringify(item.result.grid).length;
    }

    await idbPutSaved(item);
    if ($('save-sim-name')) $('save-sim-name').value = '';
    await refreshSavedCountBadge();
    await renderSavedSimsList();
    showToast(kind === 'simulation' ? `Saved simulation "${name}" with full result.` : `Saved config "${name}".`);
  } catch (err) {
    showToast(`Save failed: ${err && err.message ? err.message : String(err)}`);
  }
}

async function openSavedItem(id) {
  try {
    const item = await idbGetSaved(id);
    if (!item) {
      showToast('Saved item not found.');
      return;
    }
    const cfg = item.config || {};
    if (cfg.simConfig) Object.assign(state.simConfig, cfg.simConfig);
    if (cfg.center) state.center = { lat: cfg.center.lat, lon: cfg.center.lon };
    state.interventions = Array.isArray(cfg.interventions) ? cfg.interventions : [];
    state.baselineInterventions = Array.isArray(cfg.baselineInterventions) ? cfg.baselineInterventions : [];
    if (typeof cfg.antecedentMm === 'number') state.antecedentMm = cfg.antecedentMm;
    if (Array.isArray(cfg.observedGauges)) state.observedGauges = cfg.observedGauges;
    updateInterventionBar();
    if (map && cfg.center) {
      map.flyTo({ center: [cfg.center.lon, cfg.center.lat], zoom: cfg.zoom || 11.4, duration: 700 });
    }
    if (item.kind === 'simulation' && item.result?.grid && item.result?.framesBuf) {
      const frames = decodeFramesBin(item.result.framesBuf);
      if (frames.length) {
        state.frameRasterCache.clear();
        state.playing = false;
        applyLoadedSimulation(item.result.grid, frames, item.result.runId || item.id, 'Saved · Instant', item.result.framesBuf);
        if (state.profile === 'researcher') setSimPhase('results');
        showToast(`Loaded "${item.name}" instantly (no re-solve needed).`);
        return;
      }
    }
    if (state.profile === 'researcher') setSimPhase('draft');
    showToast(`Loaded config "${item.name}". Click Run Simulation when ready.`);
  } catch (err) {
    showToast(`Failed to open saved item: ${err && err.message ? err.message : String(err)}`);
  }
}

async function deleteSavedItem(id) {
  try {
    await idbDeleteSaved(id);
    await refreshSavedCountBadge();
    await renderSavedSimsList();
  } catch (err) {
    showToast(`Delete failed: ${err && err.message ? err.message : String(err)}`);
  }
}

async function renderSavedSimsList() {
  const list = $('saved-sims-list');
  const summary = $('saved-sims-summary');
  if (!list) return;
  try {
    const items = await idbAllSaved();
    if (summary) {
      const totalKb = Math.round(items.reduce((acc, x) => acc + (x.sizeBytes || 0), 0) / 1024);
      summary.textContent = `${items.length} saved item${items.length === 1 ? '' : 's'}${totalKb > 0 ? ` · ${(totalKb / 1024).toFixed(1)} MB` : ''}`;
    }
    list.replaceChildren();
    if (!items.length) {
      const empty = document.createElement('div');
      empty.style.cssText = 'padding:14px;text-align:center;font-size:12px;color:var(--ink-3);background:var(--hud-well);border-radius:8px';
      empty.textContent = 'No saved configs or simulations yet. Save your current setup or completed run above.';
      list.appendChild(empty);
      return;
    }
    for (const item of items) {
      const row = document.createElement('div');
      row.className = 'saved-sim-row';

      const info = document.createElement('div');
      info.className = 'saved-sim-info';

      const title = document.createElement('div');
      title.className = 'saved-sim-title';
      const badge = document.createElement('span');
      badge.className = `saved-sim-badge ${item.kind === 'simulation' ? 'sim' : 'cfg'}`;
      badge.textContent = item.kind === 'simulation' ? 'Result Saved' : 'Config';
      const nameSpan = document.createElement('span');
      nameSpan.textContent = item.name || 'Untitled';
      title.appendChild(badge);
      title.appendChild(nameSpan);

      const sc = item.config?.simConfig || {};
      const editsCount = (item.config?.interventions || []).length;
      const when = item.createdAt ? new Date(item.createdAt).toLocaleString([], { month: 'short', day: 'numeric', hour: '2-digit', minute: '2-digit' }) : '';
      const sizeStr = item.sizeBytes ? ` · ${(item.sizeBytes / (1024 * 1024)).toFixed(2)} MB` : '';
      const meta = document.createElement('div');
      meta.className = 'saved-sim-meta';
      meta.textContent = `${sc.horizon || '5d'} · ${sc.startDry ? 'Dry start' : 'Live t=0'} · ${editsCount} edits · ${when}${sizeStr}`;

      info.appendChild(title);
      info.appendChild(meta);

      const actions = document.createElement('div');
      actions.className = 'saved-sim-actions';
      const openBtn = document.createElement('button');
      openBtn.className = 'btn btn-xs primary';
      openBtn.textContent = 'Open';
      openBtn.addEventListener('click', () => openSavedItem(item.id));
      const delBtn = document.createElement('button');
      delBtn.className = 'btn btn-xs';
      delBtn.textContent = 'Delete';
      delBtn.addEventListener('click', () => deleteSavedItem(item.id));
      actions.appendChild(openBtn);
      actions.appendChild(delBtn);

      row.appendChild(info);
      row.appendChild(actions);
      list.appendChild(row);
    }
  } catch (err) {
    list.textContent = `Could not read browser storage: ${err && err.message ? err.message : String(err)}`;
  }
}

function buildShareUrl() {
  const qs = new URLSearchParams();
  const c = map ? map.getCenter() : { lat: state.center.lat, lng: state.center.lon };
  qs.set('tab', state.profile === 'researcher' ? 'simulate' : 'live');
  qs.set('lat', c.lat.toFixed(4));
  qs.set('lon', c.lng.toFixed(4));
  if (map) qs.set('zoom', map.getZoom().toFixed(2));
  qs.set('basemap', state.basemap);
  qs.set('layer', state.layer);
  if (state.boundaryGeoJson && state.activeBoundaryName) {
    qs.set('focus', state.activeBoundaryName);
  }
  // Live tab shares ONLY the clean map view; Simulate tab shares the full scenario
  if (state.profile === 'researcher') {
    const sc = state.simConfig;
    qs.set('horizon', sc.horizon || '2d');
    qs.set('mode', sc.mode);
    if (sc.mode === 'stress') {
      qs.set('stress_mm', String(sc.stressMmDay));
      qs.set('stress_days', String(sc.stressDays));
      if (sc.stressPadM > 0) qs.set('stress_pad', String(sc.stressPadM));
    } else {
      qs.set('rain', String(sc.rainfallMmHr));
      qs.set('dur', String(sc.durationS));
      if (sc.rainMult !== 1) qs.set('rain_mult', String(sc.rainMult));
    }
    if (sc.startDry) qs.set('start_dry', '1');
    if (!sc.enableEvap) qs.set('evap', '0');
    if (!sc.enableDrain) qs.set('drain', '0');
    if (sc.urbanDrainMmHr > 0) qs.set('drain_mm_hr', String(sc.urbanDrainMmHr));
    if (Number.isFinite(sc.stormDrainScore) && Math.abs(sc.stormDrainScore - 0.5) > 0.001) qs.set('drain_score', String(sc.stormDrainScore));
    if (Number.isFinite(sc.manningN) && Math.abs(sc.manningN - 0.035) > 0.0005) qs.set('manning', String(sc.manningN));
    if (sc.boundary && sc.boundary !== 'transmissive') qs.set('boundary', sc.boundary);
    if (sc.compute && sc.compute !== 'auto') qs.set('compute', sc.compute);
    const activeStops = normalizeStormStops(sc.stormStops);
    if (activeStops.length > 0) {
      qs.set('stops', activeStops.map((s) => `${s.start_min}-${s.end_min}:${s.rain_mm_hr}`).join(','));
    }
    if (Number.isFinite(state.speed) && state.speed !== 1) qs.set('speed', String(state.speed));
    if (sc.tideMode !== 'live') qs.set('tide', sc.tideMode);
    if (sc.soil !== 'impervious') qs.set('soil', sc.soil);
  }
  return `${window.location.origin}${window.location.pathname}?${qs.toString()}`;
}

async function copyShareLink() {
  const url = buildShareUrl();
  try { window.history.replaceState(null, '', url); } catch (_) {}
  try {
    await navigator.clipboard.writeText(url);
    showToast('Shareable scenario link copied to clipboard.');
  } catch (_) {
    showToast('Scenario URL updated in address bar.');
  }
}

function populateLayersModal() {
  const p = state.displayPrefs;
  $('opt-show-flood').checked = p.showFlood;
  $('opt-show-rivers').checked = p.showRivers;
  $('opt-show-boundary').checked = p.showBoundary;
  $('opt-show-markers').checked = p.showMarkers;
  $('opt-show-particles').checked = p.showParticles;
  $('opt-is-3d').checked = p.is3D;
  $('opt-show-labels').checked = p.showLabels;
  $('opt-basemap').value = p.basemap;
  $('opt-layer').value = p.layer;
  $('opt-cutoff').value = String(p.depthCutoffM);
  if ($('val-cutoff')) {
    const cm = Math.round((p.depthCutoffM || 0.08) * 100);
    $('val-cutoff').textContent = state.userOverrideCutoff ? `${cm} cm` : `${cm} cm (Auto)`;
  }
  const fPct = Math.round((p.floodOpacity || 0.95) * 100);
  $('opt-flood-opacity').value = String(fPct);
  $('val-flood-opacity').textContent = `${fPct}%`;
  const rPct = Math.round((p.riverOpacity || 0.72) * 100);
  $('opt-river-opacity').value = String(rPct);
  $('val-river-opacity').textContent = `${rPct}%`;
  $('opt-units').value = p.units;
  if ($('opt-clock')) $('opt-clock').value = p.clock;
  $('opt-show-metrics').checked = p.showMetrics;
  $('opt-show-legend').checked = p.showLegend;
}

function openLayersModal() {
  populateLayersModal();
  $('layers-modal').classList.remove('hidden');
}

function applyDisplayPrefsToMap() {
  const p = state.displayPrefs;
  state.particlesOn = p.showParticles;
  if ($('btn-particles')) $('btn-particles').classList.toggle('active', p.showParticles);
  if (p.basemap !== state.basemap) setBasemap(p.basemap);
  if (p.is3D !== state.is3D) {
    state.is3D = p.is3D;
    if (map) {
      try {
        map.setTerrain(state.is3D && state.profile !== 'public' && map.getSource('arus-terrarium-dem')
          ? { source: 'arus-terrarium-dem', exaggeration: 1.35 }
          : null);
      } catch (_) {}
      map.easeTo({ pitch: state.is3D ? 48 : 0, bearing: state.is3D ? -16 : 0, duration: 400 });
    }
  }
  const layerPanel = document.querySelector('.layer-panel');
  if (layerPanel && document.documentElement.dataset.presentation !== 'true') {
    layerPanel.classList.toggle('hidden', !p.showLegend);
  }
  if (map && layersReady) {
    const setVis = (id, on) => { if (map.getLayer(id)) map.setLayoutProperty(id, 'visibility', on ? 'visible' : 'none'); };
    const useWebglSim = state.profile === 'researcher' && webglFlood.isSupported() && webglFlood.isAttached();
    setVis('arus-water-smooth', p.showFlood && !useWebglSim);
    webglFlood.setOpacity(p.floodOpacity);
    webglFlood.setMinDepth(p.depthCutoffM || 0.08);
    webglFlood.setVisible(state.profile === 'researcher' && p.showFlood);
    setVis('arus-particles-line', p.showFlood && p.showParticles);
    setVis('arus-river-line', p.showRivers);
    setVis('arus-river-halo', p.showRivers);
    setVis('arus-region-outline', p.showBoundary);
    setVis('arus-region-mask-fill', p.showBoundary);
    setVis('sat-labels', p.showLabels);
    setVis('arus-domain-outline', p.showBoundary && !state.boundaryGeoJson && document.documentElement.dataset.presentation !== 'true');
    setVis('arus-hotspots-circle', p.showMarkers);
    setVis('arus-hotspots-label', p.showMarkers);
    setVis('arus-hotspots-tide', p.showMarkers);
    const floodOp = floodOpacityExpr(p.floodOpacity);
    if (map.getLayer('arus-water-smooth')) map.setPaintProperty('arus-water-smooth', 'raster-opacity', floodOp);
    for (const basinId of state.liveOverlays.keys()) {
      const lid = `arus-live-layer-${basinId}`;
      if (map.getLayer(lid)) map.setPaintProperty(lid, 'raster-opacity', floodOp);
    }
    if (map.getLayer('arus-river-line')) map.setPaintProperty('arus-river-line', 'line-opacity', p.riverOpacity);
    if (map.getLayer('arus-river-halo')) map.setPaintProperty('arus-river-halo', 'line-opacity', p.riverOpacity * 0.45);
    const style = map.getStyle();
    if (style && Array.isArray(style.layers)) {
      for (const lyr of style.layers) {
        if (lyr.type === 'symbol' && !lyr.id.startsWith('arus-')) {
          map.setLayoutProperty(lyr.id, 'visibility', p.showLabels ? 'visible' : 'none');
        }
      }
    }
  }
  setLayer(p.layer);
  updateLiveMetrics();
  updateTimeReadout();
}

function applyLayersModalDraft() {
  state.displayPrefs = {
    showFlood: $('opt-show-flood').checked,
    showRivers: $('opt-show-rivers').checked,
    showBoundary: $('opt-show-boundary').checked,
    showMarkers: $('opt-show-markers').checked,
    showParticles: $('opt-show-particles').checked,
    is3D: $('opt-is-3d').checked,
    showLabels: $('opt-show-labels').checked,
    basemap: $('opt-basemap').value,
    layer: $('opt-layer').value,
    depthCutoffM: parseFloat($('opt-cutoff').value) || 0.08,
    floodOpacity: (parseInt($('opt-flood-opacity').value, 10) || 95) / 100,
    riverOpacity: (parseInt($('opt-river-opacity').value, 10) || 72) / 100,
    units: $('opt-units').value,
    clock: $('opt-clock')?.value || state.displayPrefs.clock || '12h',
    timezone: state.displayPrefs.timezone || 'local',
    showMetrics: $('opt-show-metrics').checked,
    showLegend: $('opt-show-legend').checked,
  };
  state.userOverrideCutoff = true;
  saveUserPrefs({ displayPrefs: state.displayPrefs });
  applyDisplayPrefsToMap();
  $('layers-modal').classList.add('hidden');
}

function switchSimTab(tab) {
  state.simConfig.mode = tab;
  document.querySelectorAll('[data-sim-tab]').forEach((el) => {
    el.classList.toggle('active', el.dataset.simTab === tab);
  });
  ['forecast', 'stress', 'physics'].forEach((t) => {
    const pane = $(`sim-tab-${t}`);
    if (pane) pane.classList.toggle('hidden', t !== tab);
  });
}

function updateStormDrainLabel(pct) {
  const el = $('sim-storm-drain-val');
  if (!el) return;
  const tag = pct <= 10 ? 'Clogged / None' : pct <= 35 ? 'Poor' : pct <= 65 ? 'Average' : pct <= 85 ? 'Good' : 'Modern Trunk';
  el.textContent = `${pct}% · ${tag}`;
}

function updateStormDrainGridStatus() {
  const st = $('sim-storm-drain-status');
  const clr = $('sim-storm-drain-clear');
  if (!st) return;
  if (Array.isArray(state.stormDrainGrid) && state.stormDrainGrid.length > 0) {
    st.textContent = `Custom grid (${state.stormDrainGrid.length} cells)`;
    if (clr) clr.classList.remove('hidden');
  } else {
    st.textContent = 'Baseline default';
    if (clr) clr.classList.add('hidden');
  }
}

function renderSimHyetoPreview() {
  const svg = $('sim-hyeto-preview');
  if (!svg) return;
  const W = 360;
  const H = 64;
  const padL = 28;
  const padR = 8;
  const padT = 8;
  const padB = 16;
  const plotW = W - padL - padR;
  const plotH = H - padT - padB;
  const stops = normalizeStormStops(state.draftStormStops);
  if (stops.length === 0) {
    svg.innerHTML = `<text x="${W / 2}" y="${H / 2 + 4}" text-anchor="middle" font-size="11" fill="var(--ink-3, #64748b)">No custom keyframes — using Live Forecast rain</text>`;
    return;
  }
  const totalMin = Math.max(1, ...stops.map((s) => s.end_min));
  const maxRain = Math.max(20, ...stops.map((s) => s.rain_mm_hr));
  let bars = '';
  for (const s of stops) {
    const x = padL + (s.start_min / totalMin) * plotW;
    const w = Math.max(2, ((s.end_min - s.start_min) / totalMin) * plotW);
    const h = (s.rain_mm_hr / maxRain) * plotH;
    const y = padT + (plotH - h);
    bars += `<rect x="${x.toFixed(1)}" y="${y.toFixed(1)}" width="${w.toFixed(1)}" height="${Math.max(1, h).toFixed(1)}" fill="${s.rain_mm_hr > 0 ? 'rgba(2,132,199,0.68)' : 'rgba(148,163,184,0.2)'}" stroke="rgba(2,132,199,0.85)" stroke-width="0.6" />`;
  }
  const midMin = Math.round(totalMin / 2);
  svg.innerHTML = `
    <line x1="${padL}" y1="${padT + plotH}" x2="${W - padR}" y2="${padT + plotH}" stroke="var(--hud-border, #cbd5e1)" stroke-width="1" />
    <line x1="${padL}" y1="${padT}" x2="${padL}" y2="${padT + plotH}" stroke="var(--hud-border, #cbd5e1)" stroke-width="1" />
    ${bars}
    <text x="${padL - 4}" y="${padT + 8}" text-anchor="end" font-size="9" fill="var(--ink-3, #64748b)">${Math.round(maxRain)}</text>
    <text x="${padL - 4}" y="${padT + plotH}" text-anchor="end" font-size="9" fill="var(--ink-3, #64748b)">0</text>
    <text x="${padL}" y="${H - 3}" text-anchor="start" font-size="9" fill="var(--ink-3, #64748b)">0m</text>
    <text x="${padL + plotW / 2}" y="${H - 3}" text-anchor="middle" font-size="9" fill="var(--ink-3, #64748b)">${midMin}m</text>
    <text x="${W - padR}" y="${H - 3}" text-anchor="end" font-size="9" fill="var(--ink-3, #64748b)">${Math.round(totalMin)}m</text>
  `;
}

function renderSimStormStopsEditor() {
  const list = $('sim-storm-stops-list');
  if (!list) return;
  const stops = Array.isArray(state.draftStormStops) ? state.draftStormStops : [];
  if (stops.length === 0) {
    list.innerHTML = '<div style="font-size:11px;color:var(--ink-3);padding:4px 2px;">Click a preset above or "+ Add Stop" to schedule dry lead-in, rain bursts, and dry recession.</div>';
    renderSimHyetoPreview();
    return;
  }
  list.innerHTML = stops.map((s, idx) => `
    <div class="storm-stop-row" data-stop-idx="${idx}">
      <input type="number" class="ctl-select stop-start" min="0" max="10080" step="5" value="${Number(s.start_min) || 0}" aria-label="Start minutes" />
      <input type="number" class="ctl-select stop-end" min="1" max="10080" step="5" value="${Number(s.end_min) || 60}" aria-label="End minutes" />
      <input type="number" class="ctl-select stop-rain" min="0" max="1000" step="5" value="${Number(s.rain_mm_hr) || 0}" aria-label="Rain mm per hr" />
      <button type="button" class="btn btn-xs stop-rm" aria-label="Remove stop">×</button>
    </div>
  `).join('');
  list.querySelectorAll('.storm-stop-row').forEach((row) => {
    const idx = parseInt(row.dataset.stopIdx, 10);
    const syncRow = () => {
      if (!state.draftStormStops[idx]) return;
      state.draftStormStops[idx].start_min = Math.max(0, parseFloat(row.querySelector('.stop-start').value) || 0);
      state.draftStormStops[idx].end_min = Math.max(1, parseFloat(row.querySelector('.stop-end').value) || 1);
      state.draftStormStops[idx].rain_mm_hr = Math.min(1000, Math.max(0, parseFloat(row.querySelector('.stop-rain').value) || 0));
      renderSimHyetoPreview();
    };
    row.querySelector('.stop-start')?.addEventListener('input', syncRow);
    row.querySelector('.stop-end')?.addEventListener('input', syncRow);
    row.querySelector('.stop-rain')?.addEventListener('input', syncRow);
    row.querySelector('.stop-rm')?.addEventListener('click', () => {
      state.draftStormStops.splice(idx, 1);
      renderSimStormStopsEditor();
    });
  });
  renderSimHyetoPreview();
}

function populateSimModal() {
  const sc = state.simConfig;
  switchSimTab(sc.mode || 'forecast');
  $('sim-horizon').value = sc.horizon || '2d';
  if ($('sim-start-mode')) $('sim-start-mode').value = sc.startDry ? 'dry' : 'live';
    const multStr = String(Number(sc.rainMult));
    $('sim-rain-mult').value = multStr;
  $('sim-stress-mm-day').value = String(sc.stressMmDay);
  $('sim-stress-days').value = String(sc.stressDays);
  $('sim-stress-pad').value = String(sc.stressPadM);
  const site = state.stressSite || state.center;
  $('sim-stress-coord').textContent = `${site.lat.toFixed(4)}°, ${site.lon.toFixed(4)}°`;
  if ($('sim-start-dry')) $('sim-start-dry').checked = sc.startDry;
  $('sim-enable-evap').checked = sc.enableEvap;
  $('sim-enable-drain').checked = sc.enableDrain;
  const sdPct = Math.round((Number.isFinite(sc.stormDrainScore) ? sc.stormDrainScore : 0.5) * 100);
  if ($('sim-storm-drain')) {
    $('sim-storm-drain').value = String(sdPct);
    updateStormDrainLabel(sdPct);
  }
  updateStormDrainGridStatus();
  if ($('sim-urban-drain')) {
    $('sim-urban-drain').value = String(Number.isFinite(sc.urbanDrainMmHr) ? sc.urbanDrainMmHr : 0);
  }
  if ($('sim-play-speed')) {
    const sp = Math.round(Math.min(5, Math.max(0.25, Number(sc.playSpeed || state.speed || 1))) * 4) / 4;
    $('sim-play-speed').value = String(sp);
    if ($('sim-play-speed-val')) $('sim-play-speed-val').textContent = `${sp}x`;
  }
  $('sim-tide-mode').value = sc.tideMode;
  $('sim-compute').value = sc.compute;
  $('sim-rain').value = String(sc.rainfallMmHr);
  $('sim-dur').value = String(sc.durationS);
  $('sim-hyeto').value = sc.hyetograph;
  $('sim-soil').value = sc.soil;
  $('sim-boundary').value = sc.boundary;
  $('sim-manning').value = String(sc.manningN);
  $('sim-wind').value = String(sc.windX);
  state.draftStormStops = Array.isArray(sc.stormStops) ? sc.stormStops.map((s) => ({ ...s })) : [];
  renderSimStormStopsEditor();
  renderServerContextBox();
}

function openSimModal() {
  populateSimModal();
  $('sim-modal').classList.remove('hidden');
}

function applySimModalDraft(shouldRun = false) {
  const sc = state.simConfig;
  sc.horizon = $('sim-horizon').value || '2d';
  sc.rainMult = parseFloat($('sim-rain-mult').value) || 1.0;
  sc.stressMmDay = parseFloat($('sim-stress-mm-day').value) || 150;
  sc.stressDays = parseInt($('sim-stress-days').value, 10) || 3;
  sc.stressPadM = parseFloat($('sim-stress-pad').value) || 0;
  sc.startDry = $('sim-start-mode') ? $('sim-start-mode').value === 'dry' : Boolean($('sim-start-dry')?.checked);
  if ($('sim-start-dry')) $('sim-start-dry').checked = sc.startDry;
  sc.enableEvap = $('sim-enable-evap').checked;
  sc.enableDrain = $('sim-enable-drain').checked;
  if ($('sim-storm-drain')) {
    sc.stormDrainScore = Math.min(1, Math.max(0, (parseFloat($('sim-storm-drain').value) || 0) / 100));
  }
  if ($('sim-urban-drain')) {
    const ud = parseFloat($('sim-urban-drain').value);
    sc.urbanDrainMmHr = Number.isFinite(ud) ? Math.min(200, Math.max(0, ud)) : 0;
  }
  if ($('sim-play-speed')) {
    const sp = Math.round(Math.min(5, Math.max(0.25, parseFloat($('sim-play-speed').value) || 1)) * 4) / 4;
    sc.playSpeed = sp;
    if (typeof window.setArusPlaybackSpeed === 'function') window.setArusPlaybackSpeed(sp);
  }
  sc.tideMode = $('sim-tide-mode').value;
  sc.compute = $('sim-compute').value;
  sc.rainfallMmHr = parseFloat($('sim-rain').value) || 280;
  sc.durationS = parseFloat($('sim-dur').value) || 360;
  sc.hyetograph = $('sim-hyeto').value;
  sc.soil = $('sim-soil').value;
  sc.boundary = $('sim-boundary').value;
  sc.manningN = parseFloat($('sim-manning').value) || 0.035;
  sc.windX = parseFloat($('sim-wind').value) || 0;
  sc.stormStops = normalizeStormStops(state.draftStormStops);
  saveUserPrefs({ simConfig: sc });
  $('sim-modal').classList.add('hidden');
  updateSimDraftSummary();
  updateFidelityPresetNote();
  renderTimelineRainSparkline();

  let runCompare = false;
  if (sc.mode === 'stress' && sc.stressPadM > 0 && state.grid) {
    const pt = state.stressSite || state.center;
    const hit = lngLatToCell(pt.lon, pt.lat);
    if (hit) {
      state.interventions = [];
      for (let dr = 0; dr <= 1; dr++) {
        for (let dc = 0; dc <= 1; dc++) {
          const c = hit.col + dc;
          const r = hit.row + dr;
          if (c < state.grid.metadata.cols && r < state.grid.metadata.rows) {
            state.interventions.push({ col: c, row: r, delta_m: sc.stressPadM, reason: 'raised site pad' });
          }
        }
      }
      updateInterventionBar();
      runCompare = true;
    }
  }
  if (shouldRun) {
    runSimulation(runCompare);
  } else {
    showToast('Parameters applied to draft — click Run Simulation when ready.');
  }
}

function renderServerContextBox() {
  const el = $('sim-context-info');
  if (!el) return;
  const resp = state.serverContext;
  if (!resp || !resp.context) {
    el.textContent = 'No regional server context configured. Running with studio scenario parameters.';
    return;
  }
  const c = resp.context;
  const basinTitle = String(c.basin_id || '').replace(/(^|[-_])\w/g, (m) => m.toUpperCase()).replace(/[-_]/g, ' ');
  const parts = [];
  parts.push(`<div><strong>Basin:</strong> ${basinTitle} · <strong>Cycle:</strong> ${c.cycle_iso}</div>`);
  if (resp.is_stale) {
    parts.push(`<div class="stale-warn">Context is stale (${Math.round(resp.age_seconds / 3600)}h old).</div>`);
  }
  if (c.mjo) {
    parts.push(`<div><span class="mjo-pill">MJO Phase ${c.mjo.phase} · Amp ${c.mjo.amplitude.toFixed(1)}</span> ${c.mjo.label}</div>`);
  }
  if (c.ensemble_15d && Array.isArray(c.ensemble_15d.days) && c.ensemble_15d.days.length > 0) {
    const peakP90 = Math.max(...c.ensemble_15d.days.map((d) => d.p90_mm || 0));
    parts.push(`<div><strong>15-Day Ensemble (${c.ensemble_15d.model}):</strong> ${c.ensemble_15d.members} members, peak P90 ${peakP90.toFixed(0)} mm/day.</div>`);
  }
  el.innerHTML = parts.join('');
}

async function fetchRegionalContext(qs) {
  if (qs.get('presentation') === '1' || qs.get('presentation') === 'true') return;
  if (qs.get('fixed') === '1' || qs.get('fixed') === 'true') return;
  try {
    const resp = await fetch(apiUrl('api/v1/context'));
    if (!resp.ok) return;
    const data = await resp.json();
    state.serverContext = data;
    const ctx = data.context;
    if (ctx && Array.isArray(ctx.wgs84_bounds) && ctx.wgs84_bounds.length === 4) {
      const [minLon, minLat, maxLon, maxLat] = ctx.wgs84_bounds;
      const inBounds = state.center.lon >= minLon && state.center.lon <= maxLon
        && state.center.lat >= minLat && state.center.lat <= maxLat;
      if (inBounds) {
        if (Number.isFinite(ctx.antecedent_rain_mm) && ctx.antecedent_rain_mm > 0) {
          state.antecedentMm = ctx.antecedent_rain_mm;
        }
        if (Array.isArray(ctx.observed_gauges) && ctx.observed_gauges.length > 0 && state.observedGauges.length === 0) {
          state.observedGauges = ctx.observed_gauges;
        }
        if (Array.isArray(ctx.interventions) && ctx.interventions.length > 0) {
          state.liveInterventions = ctx.interventions;
        }
        if (ctx.spatial_rain_grid) {
          state.spatialRainGrid = ctx.spatial_rain_grid;
          if (!qs.has('rain')) state.simConfig.rainfallMmHr = 0;
          const nHrs = ctx.spatial_rain_grid.hourly_mm?.[0]?.length || 0;
          if (nHrs > 0 && !qs.has('span_hours')) {
            state.spanHours = nHrs;
            const parsedStart = Date.parse(ctx.cycle_iso);
            if (Number.isFinite(parsedStart)) state.startEpochMs = parsedStart;
            state.tzLabel = 'MYT';
          }
        }
        if (Array.isArray(ctx.hourly_tide_m) && ctx.hourly_tide_m.length > 0) state.hourlyTideM = ctx.hourly_tide_m;
      }
    }
    if (ctx && Array.isArray(ctx.interventions) && ctx.interventions.length > 0) {
      state.liveInterventions = ctx.interventions;
      state.staticVectorsDirty = true;
    }
    renderServerContextBox();
    renderIncidentMarkers();
    if (state.grid) renderFloodCanvas(false);
  } catch (_) { /* optional server context */ }
}

function applyUserPrefs(qs) {
  if (qs.get('presentation') === '1' || qs.get('presentation') === 'true') return;
  if (qs.get('fixed') === '1' || qs.get('fixed') === 'true') return;
  const prefs = loadUserPrefs();
  if (prefs.last_center && !qs.has('lat') && !qs.has('lon')) {
    const lc = prefs.last_center;
    if (Number.isFinite(lc.lat) && Number.isFinite(lc.lon)) {
      state.center = { lat: lc.lat, lon: lc.lon };
      if (Number.isFinite(lc.zoom) && !qs.has('zoom')) state.initZoom = lc.zoom;
      if (Number.isFinite(lc.pitch) && !qs.has('pitch')) state.initPitch = lc.pitch;
      if (Number.isFinite(lc.bearing) && !qs.has('bearing')) state.initBearing = lc.bearing;
      if (lc.label) setCustomPresetLabel(lc.label);
    }
  }
  if ($('btn-play')) $('btn-play').textContent = state.playing ? '❚❚' : '▶';
  if ($('btn-env')) {
    $('btn-env').textContent = state.envelopeMode ? 'Peak' : 'Step';
    $('btn-env').classList.toggle('active', state.envelopeMode);
  }
  if (prefs.profile) setUiProfile(prefs.profile, false);
  if (prefs.displayPrefs && typeof prefs.displayPrefs === 'object') {
    state.displayPrefs = { ...state.displayPrefs, ...prefs.displayPrefs };
    if (!qs.has('basemap')) {
      state.basemap = state.displayPrefs.basemap;
      document.documentElement.dataset.theme = state.basemap === 'topo' ? 'light' : 'dark';
    }
    state.is3D = Boolean(state.displayPrefs.is3D);
    state.layer = state.displayPrefs.layer || 'depth';
    state.particlesOn = Boolean(state.displayPrefs.showParticles);
  }
  if (prefs.simConfig && typeof prefs.simConfig === 'object') {
    state.simConfig = { ...state.simConfig, ...prefs.simConfig };
  }
}

async function fetchAndApplyServerConfig(qs) {
  try {
    const resp = await fetch(apiUrl('api/v1/config'));
    if (!resp.ok) return;
    const cfg = await resp.json();
    state.serverConfig = cfg;
    studioCapabilities.hydrate(cfg);
    updateFidelityPresetNote();
    fetchCatalogBoundaries();
    if (cfg.instance_title) document.title = cfg.instance_title;
    if (Array.isArray(cfg.presets) && cfg.presets.length > 0) {
      SERVER_PRESETS = cfg.presets.map((p) => ({
        id: p.id,
        name: p.name,
        lon: p.lon,
        lat: p.lat,
        zoom: p.zoom,
        pitch: Number.isFinite(p.pitch) ? p.pitch : 0,
        bearing: Number.isFinite(p.bearing) ? p.bearing : 0,
        boundaryQuery: p.boundary_query || null,
        liveBasin: p.live_basin || null,
        isServer: true,
      }));
      rebuildPresetDropdown();
    }
    const defaultProfile = cfg.default_ui_profile || (cfg.mode === 'hosted' ? 'public' : 'researcher');
    setUiProfile(defaultProfile, false);
    const f = cfg.features || {};
    const hide = (el) => { if (el) el.style.display = 'none'; };
    if (f.allow_simulation === false) {
      hide($('profile-tabs'));
      hide($('btn-open-sim'));
      hide($('btn-saved-sims'));
      setUiProfile('public', false);
    }
    if (f.allow_interventions === false) {
      document.querySelectorAll('[data-tool="bund"], [data-tool="pond"]').forEach(hide);
      hide($('btn-compare'));
      if ($('sim-stress-pad')) $('sim-stress-pad').disabled = true;
      hide($('btn-stress-pick'));
    }
    if (f.allow_byod_dem_upload === false) {
      hide($('file-asc'));
      document.querySelectorAll('label[for="file-asc"]').forEach(hide);
    }
    if (f.allow_mp4_export === false && typeof MediaRecorder === 'undefined') {
      hide($('btn-rec'));
    }
    if (f.allow_direct_nwp_fetch === false) {
      hide($('nwp-section'));
    }
    if (f.allow_gis_export === false) {
      hide($('btn-export-asc'));
      hide($('btn-export-csv'));
    }
    if (cfg.mode === 'hosted' && !qs.get('presentation') && !qs.get('fixed')) {
      try {
        if (!window.localStorage.getItem('arus.about.ack.v1') && $('about-modal')) {
          $('about-modal').classList.remove('hidden');
        }
      } catch (_) {}
    }
    const prefs = loadUserPrefs();
    const dv = cfg.default_view;
    if (dv && !qs.has('lat') && !qs.has('lon') && !prefs.last_center) {
      if (Number.isFinite(dv.lat) && Number.isFinite(dv.lon)) {
        state.center = { lat: dv.lat, lon: dv.lon };
        const matched = PRESETS.find((p) => Math.abs(p.lat - dv.lat) < 0.02 && Math.abs(p.lon - dv.lon) < 0.02);
        if (matched && $('preset-select')) {
          $('preset-select').value = matched.id;
        } else {
          setCustomPresetLabel(`Default · ${dv.lat.toFixed(4)}, ${dv.lon.toFixed(4)}`);
        }
      }
      if (!qs.has('zoom') && Number.isFinite(dv.zoom)) state.initZoom = dv.zoom;
      if (!qs.has('basemap') && !prefs.displayPrefs?.basemap && (dv.basemap === 'topo' || dv.basemap === 'sat' || dv.basemap === 'dark')) {
        state.basemap = dv.basemap;
        state.displayPrefs.basemap = dv.basemap;
        document.documentElement.dataset.theme = dv.basemap === 'topo' ? 'light' : 'dark';
      }
    }
  } catch (_) { /* server config optional in offline mode */ }
}

// Privacy-first client error feedback (zero PII/cookies, max 5 reports per session)
const reportedErrors = new Set();
function reportClientError(kind, message, source = '') {
  if (reportedErrors.size >= 5) return;
  const msg = String(message || '').slice(0, 500);
  const key = `${kind}:${msg.slice(0, 120)}`;
  if (!msg || reportedErrors.has(key)) return;
  reportedErrors.add(key);
  try {
    fetch(apiUrl('api/v1/telemetry/error'), {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      keepalive: true,
      body: JSON.stringify({
        kind,
        message: msg,
        source: String(source || '').slice(0, 160),
        profile: state.profile,
        engine: state.activeEngine,
      }),
    }).catch(() => {});
  } catch (_) {}
}
window.addEventListener('error', (e) => {
  reportClientError('error', e.message || 'Script error', `${e.filename || ''}:${e.lineno || 0}`);
});
window.addEventListener('unhandledrejection', (e) => {
  reportClientError('unhandledrejection', e.reason?.message || String(e.reason || 'Promise rejected'));
});

function applyStartupParams() {
  const qs = new URLSearchParams(window.location.search);
  const tab = qs.get('tab');
  if (tab === 'simulate') setUiProfile('researcher', false);
  else if (tab === 'live') setUiProfile('public', false);
  const horizon = qs.get('horizon');
  if (horizon && ['6h', '1d', '2d', '3d', '5d'].includes(horizon)) state.simConfig.horizon = horizon;
  const lat = parseFloat(qs.get('lat'));
  const lon = parseFloat(qs.get('lon'));
  if (Number.isFinite(lat) && Number.isFinite(lon)) {
    state.center = { lat, lon };
    state.fixedView = true;
    setCustomPresetLabel(`Custom · ${lat.toFixed(4)}, ${lon.toFixed(4)}`);
  }
  const zoom = parseFloat(qs.get('zoom') ?? qs.get('z'));
  if (Number.isFinite(zoom)) {
    state.initZoom = zoom;
    state.fixedView = true;
  }
  const pitch = parseFloat(qs.get('pitch'));
  if (Number.isFinite(pitch)) state.initPitch = pitch;
  const bearing = parseFloat(qs.get('bearing'));
  if (Number.isFinite(bearing)) state.initBearing = bearing;
  const basemap = qs.get('basemap');
  if (basemap === 'topo' || basemap === 'sat' || basemap === 'dark') {
    state.basemap = basemap;
    state.displayPrefs.basemap = basemap;
    document.documentElement.dataset.theme = basemap === 'topo' ? 'light' : 'dark';
    document.querySelectorAll('[data-basemap]').forEach((el) => {
      el.classList.toggle('active', el.dataset.basemap === basemap);
    });
  }
  if (qs.get('presentation') === '1' || qs.get('presentation') === 'true') {
    document.documentElement.dataset.presentation = 'true';
  }
  if (qs.get('fixed') === '1' || qs.get('fixed') === 'true') {
    state.fixedView = true;
  }
  if (qs.get('autoplay') === '0' || qs.get('autoplay') === 'false') {
    state.playing = false;
    $('btn-play').textContent = '▶';
  }
  const scen = {};
  const rain = parseFloat(qs.get('rain'));
  if (Number.isFinite(rain)) scen.rainfall_mm_per_hr = rain;
  const dur = parseFloat(qs.get('dur'));
  if (Number.isFinite(dur)) scen.duration_s = dur;
  const wind = parseFloat(qs.get('wind'));
  if (Number.isFinite(wind)) scen.wind_x_m_per_s = wind;
  if (qs.get('soil')) scen.soil = qs.get('soil');
  if (qs.get('hyetograph')) scen.hyetograph = qs.get('hyetograph');
  if (qs.get('boundary')) scen.boundary = qs.get('boundary');
  if (qs.get('start_iso')) scen.start_iso = qs.get('start_iso');
  if (qs.get('tz')) scen.tz_label = qs.get('tz');
  const spanHours = parseFloat(qs.get('span_hours'));
  if (Number.isFinite(spanHours) && spanHours > 0) scen.span_hours = spanHours;
  const antMm = parseFloat(qs.get('antecedent_mm'));
  if (Number.isFinite(antMm) && antMm > 0) scen.antecedent_rain_mm = antMm;
  if (qs.get('profile') === 'public' || qs.get('profile') === 'researcher') {
    setUiProfile(qs.get('profile'), false);
  }
  if (qs.get('layer') && ['depth', 'velocity', 'hazard', 'arrival', 'diff'].includes(qs.get('layer'))) {
    state.layer = qs.get('layer');
    state.displayPrefs.layer = state.layer;
  }
  if (qs.get('mode') && ['forecast', 'stress', 'physics'].includes(qs.get('mode'))) {
    state.simConfig.mode = qs.get('mode');
  }
  const rMult = parseFloat(qs.get('rain_mult'));
  if (Number.isFinite(rMult) && rMult > 0) state.simConfig.rainMult = rMult;
  const sMm = parseFloat(qs.get('stress_mm'));
  if (Number.isFinite(sMm) && sMm > 0) state.simConfig.stressMmDay = sMm;
  const sDays = parseInt(qs.get('stress_days'), 10);
  if (Number.isFinite(sDays) && sDays >= 1 && sDays <= 5) state.simConfig.stressDays = sDays;
  const sPad = parseFloat(qs.get('stress_pad'));
  if (Number.isFinite(sPad) && sPad >= 0) state.simConfig.stressPadM = sPad;
  if (qs.get('start_dry') === '1') state.simConfig.startDry = true;
  if (qs.get('evap') === '0') state.simConfig.enableEvap = false;
  if (qs.get('drain') === '0') state.simConfig.enableDrain = false;
  const rawLayers = qs.get('layers');
  const rawTime = qs.get('t');
  const rawAnn = qs.get('ann');
  if (rawLayers || rawTime || rawAnn) {
    state.urlOverlay = {
      layers: rawLayers
        ? rawLayers.split(',').map((s) => s.trim()).filter(Boolean)
        : [],
      timeUtc: rawTime ? rawTime.trim() : null,
      annotations: rawAnn ? decodeBase64UrlJson(rawAnn) : [],
    };
  }
  const drainMmHr = parseFloat(qs.get('drain_mm_hr'));
  if (Number.isFinite(drainMmHr) && drainMmHr >= 0 && drainMmHr <= 200) {
    state.simConfig.urbanDrainMmHr = drainMmHr;
  }
  const drainScore = parseFloat(qs.get('drain_score'));
  if (Number.isFinite(drainScore) && drainScore >= 0 && drainScore <= 1) {
    state.simConfig.stormDrainScore = drainScore;
  }
  const manningVal = parseFloat(qs.get('manning'));
  if (Number.isFinite(manningVal) && manningVal >= 0.005 && manningVal <= 0.5) {
    state.simConfig.manningN = manningVal;
  }
  if (qs.get('soil') && ['impervious', 'green-ampt'].includes(qs.get('soil'))) {
    state.simConfig.soil = qs.get('soil');
  }
  if (qs.get('boundary') && ['transmissive', 'closed'].includes(qs.get('boundary'))) {
    state.simConfig.boundary = qs.get('boundary');
  }
  if (qs.get('compute') && ['auto', 'server'].includes(qs.get('compute'))) {
    state.simConfig.compute = qs.get('compute');
  }
  const presetParam = (qs.get('preset') || '').toLowerCase();
  if (presetParam === 'dry-burst-drain') {
    state.simConfig.stormStops = [
      { start_min: 0, end_min: 60, rain_mm_hr: 0 },
      { start_min: 60, end_min: 120, rain_mm_hr: 55 },
      { start_min: 120, end_min: 360, rain_mm_hr: 0 },
    ];
    state.draftStormStops = state.simConfig.stormStops.map((s) => ({ ...s }));
    if (!qs.has('drain_mm_hr')) state.simConfig.urbanDrainMmHr = 30;
    state.simConfig.startDry = true;
  } else if (presetParam === '100yr') {
    state.simConfig.stormStops = [
      { start_min: 0, end_min: 30, rain_mm_hr: 0 },
      { start_min: 30, end_min: 150, rain_mm_hr: 140 },
      { start_min: 150, end_min: 360, rain_mm_hr: 0 },
    ];
    state.draftStormStops = state.simConfig.stormStops.map((s) => ({ ...s }));
    state.simConfig.startDry = true;
  }
  const stopsParam = qs.get('stops');
  if (stopsParam) {
    const parsedStops = [];
    for (const seg of stopsParam.split(',')) {
      const m = seg.trim().match(/^(\d+(?:\.\d+)?)-(\d+(?:\.\d+)?):(\d+(?:\.\d+)?)$/);
      if (!m) continue;
      const startMin = parseFloat(m[1]);
      const endMin = parseFloat(m[2]);
      const rainMm = parseFloat(m[3]);
      if (Number.isFinite(startMin) && Number.isFinite(endMin) && endMin > startMin && Number.isFinite(rainMm) && rainMm >= 0 && rainMm <= 1000) {
        parsedStops.push({ start_min: startMin, end_min: endMin, rain_mm_hr: rainMm });
      }
    }
    if (parsedStops.length > 0) {
      state.simConfig.stormStops = parsedStops;
      state.draftStormStops = parsedStops.map((s) => ({ ...s }));
    }
  }
  const urlSpeed = parseFloat(qs.get('speed'));
  if (Number.isFinite(urlSpeed) && urlSpeed >= 0.25 && urlSpeed <= 5) {
    const sp = Math.round(urlSpeed * 4) / 4;
    state.simConfig.playSpeed = sp;
    if (typeof window.setArusPlaybackSpeed === 'function') window.setArusPlaybackSpeed(sp);
  }
  if (qs.get('tide') && ['live', 'spring-high', 'off'].includes(qs.get('tide'))) {
    state.simConfig.tideMode = qs.get('tide');
  }
  if (Object.keys(scen).length > 0) window.arusDirector.setScenario(scen);
}

window.arusStudio = state.studio;

async function bootStudio() {
  const qs = new URLSearchParams(window.location.search);
  wireUi();
  initOverlayControls();
  await fetchAndApplyServerConfig(qs);
  applyUserPrefs(qs);
  updateFidelityPresetNote();
  applyStartupParams();
  await fetchRegionalContext(qs);
  initMap();
  setLayer(state.layer || 'depth');
  requestAnimationFrame(animationLoop);
}

/* ===== Relief Centers (Shelters) + Rain & Wind (Arus QPF) Overlays ===== */
const overlayState = {
  showShelters: true,
  showFlashFlood: true,
  showWeather: true,
  shelterData: null,
  shelterMarkers: [],
  rainObsData: null,
  rainObsLoading: false,
  ff1Patches: null,
  ff1Loading: false,
  serverAlerts: null,
  serverAlertsLoading: false,
  serverAlertsUnsupported: false,
  serverAlertsFetchedMs: 0,
  ffrAlerts: [],
  ffrMarkers: [],
  ffrMarkerKey: '',
  activeFfrPopup: null,
  weatherCanvas: null,
  showSynoptic: false,
  synopticData: null,
  synopticFetchedAt: 0,
  synopticEtag: '',
  synopticLoading: false,
  synopticPopup: null,
  synopticLastKey: '',
  selectedSynopticId: null,
  synopticPanelEl: null,
  synopticMarkers: [],
};

function initOverlayControls() {
  const cbSh = $('ov-shelters');
  const cbFfr = $('ov-flash-flood');
  const cbWx = $('ov-weather');
  const cbSyn = $('ov-synoptic');
  const cbCh = $('ov-river-channels');
  const wxLeg = $('weather-legend');
  if (cbCh) {
    cbCh.checked = Boolean(overlayState.showRiverChannels);
    cbCh.addEventListener('change', () => {
      overlayState.showRiverChannels = !!cbCh.checked;
      ensureRiverChannelsLayer();
    });
  }
  // Load viewport river channel polygons quietly on pan/zoom for bank-to-bank pin hit-testing
  if (map) {
    if (map.isStyleLoaded()) ensureRiverChannelsLayer();
    else map.once('load', () => ensureRiverChannelsLayer());
    map.on('moveend', () => ensureRiverChannelsLayer());
  }
  if (cbSh) {
    cbSh.checked = overlayState.showShelters;
    cbSh.addEventListener('change', () => {
      overlayState.showShelters = !!cbSh.checked;
      renderShelterMarkers();
    });
  }
  if (cbFfr) {
    cbFfr.checked = overlayState.showFlashFlood;
    cbFfr.addEventListener('change', () => {
      overlayState.showFlashFlood = !!cbFfr.checked;
      renderFlashFloodOverlay(true);
    });
  }
  if (cbWx) {
    cbWx.checked = overlayState.showWeather;
    if (wxLeg) wxLeg.classList.toggle('hidden', !overlayState.showWeather);
    cbWx.addEventListener('change', () => {
      overlayState.showWeather = !!cbWx.checked;
      if (wxLeg) wxLeg.classList.toggle('hidden', !overlayState.showWeather);
      renderWeatherOverlay();
    });
  }
  if (cbSyn) {
    cbSyn.checked = Boolean(overlayState.showSynoptic);
    cbSyn.addEventListener('change', () => {
      overlayState.showSynoptic = !!cbSyn.checked;
      if (!overlayState.showSynoptic) {
        _closeSynopticSelection();
      }
      renderSynopticOverlay(true, true);
    });
  }
}

let _shelterFetchPromise = null;
async function loadAndRenderShelters() {
  if (overlayState.shelterData) {
    renderShelterMarkers();
    return;
  }
  if (!_shelterFetchPromise) {
    _shelterFetchPromise = fetch('/api/v1/live/shelters')
      .then((resp) => (resp.ok ? resp.json() : null))
      .then((data) => {
        if (data) overlayState.shelterData = data;
      })
      .catch(() => {})
      .finally(() => {
        _shelterFetchPromise = null;
      });
  }
  await _shelterFetchPromise;
  renderShelterMarkers();
}

function clearShelterMarkers() {
  if (overlayState.activeShelterPopup) {
    try { overlayState.activeShelterPopup.remove(); } catch (_) {}
    overlayState.activeShelterPopup = null;
  }
  for (const mk of overlayState.shelterMarkers) {
    try { mk.remove(); } catch (_) {}
  }
  overlayState.shelterMarkers = [];
}

function _escShelter(s) {
  return String(s).replace(/[&<>"']/g, (ch) => ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;' }[ch]));
}

function renderShelterMarkers() {
  clearShelterMarkers();
  const cntEl = $('ov-shelters-count');
  const pts = (overlayState.shelterData && Array.isArray(overlayState.shelterData.points))
    ? overlayState.shelterData.points
    : [];
  const active = pts.filter((p) => {
    const lat = Number(p.latti ?? p.lat ?? 0);
    const lon = Number(p.longi ?? p.lon ?? 0);
    const occ = Number(p.mangsa ?? p.occupants ?? 0);
    const haz = String(p.bencana ?? p.hazard ?? '').toLowerCase();
    const isFlood = !haz || haz.includes('banjir') || haz.includes('flood');
    return isFlood && Number.isFinite(lat) && Number.isFinite(lon) && lat !== 0 && lon !== 0 && occ > 0;
  });
  if (cntEl) cntEl.textContent = active.length > 0 ? String(active.length) : '';
  if (!overlayState.showShelters || !map) return;

  const updated = overlayState.shelterData?.fetched_utc || '';
  const roofSvg = '<svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="#ffffff" stroke-width="2.4" stroke-linecap="round" stroke-linejoin="round"><path d="M3 11L12 4l9 7"/><path d="M5 10v9h14v-9"/><path d="M9.5 19v-5h5v5"/></svg>';

  for (const p of active) {
    const lat = Number(p.latti ?? p.lat);
    const lon = Number(p.longi ?? p.lon);
    const occ = Number(p.mangsa ?? p.occupants ?? 0);
    const fam = Number(p.keluarga ?? p.families ?? 0);
    const capPct = Number(p.kapasiti ?? p.capacity_pct ?? 0);
    const cls = capPct >= 95 ? 'cap-crit' : (capPct >= 70 ? 'cap-warn' : 'cap-ok');

    const el = document.createElement('div');
    el.className = `shelter-pin ${cls}`;
    el.title = `${p.name || 'Relief Center'} (${occ})`;
    el.innerHTML = roofSvg;

    const name = _escShelter(p.name || 'Relief Center');
    const area = _escShelter([p.mukim, p.daerah, p.negeri].filter(Boolean).join(', '));
    const hazard = _escShelter(p.bencana || p.hazard || 'Flood');
    const capStr = Number.isFinite(capPct) && capPct > 0 ? `${Math.round(capPct)}%` : '—';
    const updStr = updated ? `Updated ${_escShelter(updated.replace('T', ' ').replace('Z', ' UTC'))}` : '';
    const html = `
      <div class="shelter-popup">
        <div class="shelter-popup-title">${name}</div>
        <div class="shelter-popup-sub">${area}</div>
        <div class="shelter-popup-grid">
          <div><div class="shelter-popup-k">Evacuees</div><div class="shelter-popup-v">${occ}</div></div>
          <div><div class="shelter-popup-k">Families</div><div class="shelter-popup-v">${fam}</div></div>
          <div><div class="shelter-popup-k">Capacity</div><div class="shelter-popup-v">${capStr}</div></div>
          <div><div class="shelter-popup-k">Hazard</div><div class="shelter-popup-v">${hazard}</div></div>
        </div>
        <div class="shelter-popup-k">${updStr}</div>
      </div>`;
    el.addEventListener('click', (ev) => {
      ev.stopPropagation();
      if (overlayState.activeShelterPopup) {
        try { overlayState.activeShelterPopup.remove(); } catch (_) {}
        overlayState.activeShelterPopup = null;
      }
      const popup = new maplibregl.Popup({ offset: 14, closeButton: true, closeOnClick: true, maxWidth: '250px' })
        .setLngLat([lon, lat])
        .setHTML(html)
        .addTo(map);
      overlayState.activeShelterPopup = popup;
      popup.on('close', () => {
        if (overlayState.activeShelterPopup === popup) overlayState.activeShelterPopup = null;
      });
      const closeBtn = popup.getElement()?.querySelector('.maplibregl-popup-close-button');
      if (closeBtn) {
        closeBtn.addEventListener('click', (ce) => {
          ce.stopPropagation();
          popup.remove();
        });
      }
    });
    const mk = new maplibregl.Marker({ element: el, anchor: 'center' })
      .setLngLat([lon, lat])
      .addTo(map);
    overlayState.shelterMarkers.push(mk);
  }
}

function ecmwfRainHrRgba(mmHr) {
  const v = Math.max(0, mmHr);
  if (v <= 0.03) return [56, 120, 178, 0];
  // Interpolate in sqrt(mm/hr) space for perceptually uniform gradient width (no sudden cliff into blue)
  const sv = Math.sqrt(v);
  const stops = [
    [0.0,             56, 120, 178,   0],
    [Math.sqrt(0.2),  54, 134, 186,  64],
    [Math.sqrt(0.8),  46, 158, 180,  98],
    [Math.sqrt(2.0),  58, 172, 134, 118],
    [Math.sqrt(4.0), 128, 182,  82, 126],
    [Math.sqrt(7.5), 196, 178,  52, 131],
    [Math.sqrt(13.0),214, 118,  42, 135],
    [Math.sqrt(22.0),196,  52,  62, 138],
    [Math.sqrt(36.0),148,  36, 130, 140],
  ];
  if (sv >= stops[stops.length - 1][0]) {
    const s = stops[stops.length - 1];
    return [s[1], s[2], s[3], s[4]];
  }
  for (let i = 0; i < stops.length - 1; i++) {
    const a = stops[i];
    const b = stops[i + 1];
    if (sv <= b[0]) {
      const k = (sv - a[0]) / Math.max(1e-6, b[0] - a[0]);
      return [
        Math.round(a[1] + k * (b[1] - a[1])),
        Math.round(a[2] + k * (b[2] - a[2])),
        Math.round(a[3] + k * (b[3] - a[3])),
        Math.round(a[4] + k * (b[4] - a[4])),
      ];
    }
  }
  return null;
}

const wxAnim = {
  ffrCanvas: null,
  ffrOffCanvas: null,
  ffrOffCtx: null,
  ffrImgData: null,
  ffrLastKey: '',
  ffrDataKey: '',
  ffrCachedAlerts: [],
  ffrDrawKey: '',
  rainCanvas: null,
  windCanvas: null,
  offCanvas: null,
  offCtx: null,
  imgData: null,
  stormCanvas: null,
  stormCtx: null,
  stormImgData: null,
  stormCompCanvas: null,
  stormCompCtx: null,
  uField: null,
  vField: null,
  projCache: null,
  field: null,       // { gw, gh, u: Float32Array, v: Float32Array, w, h }
  particles: [],
  rafId: null,
  lastKey: '',
  moving: false,
  moveRef: null,
  meta: null,
  metaLoading: false,
  stepCache: new Map(), // stepH -> { width, height, data: Uint8ClampedArray }
  stepLoading: new Set(),
};

function resetWeatherTransform() {
  if (wxAnim.ffrCanvas) wxAnim.ffrCanvas.style.transform = '';
  if (wxAnim.rainCanvas) wxAnim.rainCanvas.style.transform = '';
  if (wxAnim.windCanvas) wxAnim.windCanvas.style.transform = '';
}

function applyWeatherMoveTransform() {
  if (!map || !wxAnim.moveRef || (!overlayState.showWeather && !overlayState.showFlashFlood)) return;
  const { lng, lat, zoom, originX, originY } = wxAnim.moveRef;
  const cur = map.project([lng, lat]);
  const scale = Math.pow(2, map.getZoom() - zoom);
  const dx = cur.x - originX;
  const dy = cur.y - originY;
  const tf = `translate(${dx.toFixed(1)}px, ${dy.toFixed(1)}px) scale(${scale.toFixed(4)})`;
  if (wxAnim.ffrCanvas && overlayState.showFlashFlood) {
    wxAnim.ffrCanvas.style.transformOrigin = `${originX.toFixed(1)}px ${originY.toFixed(1)}px`;
    wxAnim.ffrCanvas.style.transform = tf;
  }
  if (wxAnim.rainCanvas && overlayState.showWeather) {
    wxAnim.rainCanvas.style.transformOrigin = `${originX.toFixed(1)}px ${originY.toFixed(1)}px`;
    wxAnim.rainCanvas.style.transform = tf;
  }
  if (wxAnim.windCanvas && overlayState.showWeather) {
    wxAnim.windCanvas.style.transformOrigin = `${originX.toFixed(1)}px ${originY.toFixed(1)}px`;
    wxAnim.windCanvas.style.transform = tf;
  }
}

function ensureWeatherCanvases() {
  if (!map) return null;
  const container = map.getContainer();
  if (!container) return null;
  if (!wxAnim.rainCanvas || !wxAnim.rainCanvas.isConnected) {
    const fcv = document.createElement('canvas');
    fcv.id = 'arus-ffr-canvas';
    fcv.style.cssText = 'position:absolute;inset:0;width:100%;height:100%;pointer-events:none;z-index:3;';
    container.appendChild(fcv);
    wxAnim.ffrCanvas = fcv;
    const rcv = document.createElement('canvas');
    rcv.id = 'arus-weather-canvas';
    rcv.style.cssText = 'position:absolute;inset:0;width:100%;height:100%;pointer-events:none;z-index:2;';
    container.appendChild(rcv);
    wxAnim.rainCanvas = rcv;
    const wcv = document.createElement('canvas');
    wcv.id = 'arus-wind-canvas';
    wcv.style.cssText = 'position:absolute;inset:0;width:100%;height:100%;pointer-events:none;z-index:2;';
    container.appendChild(wcv);
    wxAnim.windCanvas = wcv;
    map.on('movestart', () => {
      if (!overlayState.showWeather && !overlayState.showFlashFlood) return;
      wxAnim.moving = true;
      const c = map.getCenter();
      const pt = map.project([c.lng, c.lat]);
      wxAnim.moveRef = { lng: c.lng, lat: c.lat, zoom: map.getZoom(), originX: pt.x, originY: pt.y };
    });
    map.on('move', () => {
      if (wxAnim.moving) applyWeatherMoveTransform();
    });
    map.on('moveend', () => {
      wxAnim.moving = false;
      wxAnim.moveRef = null;
      resetWeatherTransform();
      if (overlayState.showWeather) renderWeatherOverlay(true);
      else if (overlayState.showFlashFlood) renderFlashFloodOverlay(true);
    });
    map.on('resize', () => {
      resetWeatherTransform();
      renderWeatherOverlay(true);
    });
    map.on('idle', () => {
      if (overlayState.showFlashFlood) renderFlashFloodOverlay(false);
    });
  }
  return wxAnim;
}

function stopWindLoop() {
  if (wxAnim.rafId) {
    cancelAnimationFrame(wxAnim.rafId);
    wxAnim.rafId = null;
  }
  if (wxAnim.windCanvas) {
    const ctx = wxAnim.windCanvas.getContext('2d');
    ctx.clearRect(0, 0, wxAnim.windCanvas.width, wxAnim.windCanvas.height);
  }
}

function startWindLoop() {
  if (wxAnim.rafId) return;
  const isMobile = window.innerWidth <= 768 || (window.matchMedia && window.matchMedia('(pointer: coarse)').matches);
  const minFrameMs = isMobile ? 33 : 25;
  let lastDrawMs = 0;
  const step = (now) => {
    if (!overlayState.showWeather || !wxAnim.field || !wxAnim.windCanvas) {
      wxAnim.rafId = null;
      return;
    }
    if (document.hidden || wxAnim.moving) {
      lastDrawMs = now;
      wxAnim.rafId = requestAnimationFrame(step);
      return;
    }
    const elapsed = lastDrawMs ? (now - lastDrawMs) : minFrameMs;
    if (elapsed < minFrameMs) {
      wxAnim.rafId = requestAnimationFrame(step);
      return;
    }
    const dtScale = Math.min(2.5, Math.max(0.5, elapsed / 16.67));
    lastDrawMs = now;
    const { gw, gh, u, v, w, h } = wxAnim.field;
    const ctx = wxAnim.windCanvas.getContext('2d');
    ctx.save();
    ctx.globalCompositeOperation = 'destination-in';
    ctx.fillStyle = 'rgba(0, 0, 0, 0.88)';
    ctx.fillRect(0, 0, w, h);
    ctx.restore();

    ctx.strokeStyle = 'rgba(255, 255, 255, 0.80)';
    ctx.lineWidth = 1.1;
    ctx.lineCap = 'round';
    ctx.beginPath();
    for (const p of wxAnim.particles) {
      const gx = (p.x / w) * (gw - 1);
      const gy = (p.y / h) * (gh - 1);
      const ix = Math.max(0, Math.min(gw - 2, Math.floor(gx)));
      const iy = Math.max(0, Math.min(gh - 2, Math.floor(gy)));
      const tx = gx - ix;
      const ty = gy - iy;
      const i00 = iy * gw + ix;
      const i10 = i00 + 1;
      const i01 = i00 + gw;
      const i11 = i01 + 1;
      const ux = u[i00]*(1-tx)*(1-ty) + u[i10]*tx*(1-ty) + u[i01]*(1-tx)*ty + u[i11]*tx*ty;
      const vy = v[i00]*(1-tx)*(1-ty) + v[i10]*tx*(1-ty) + v[i01]*(1-tx)*ty + v[i11]*tx*ty;
      const spd = Math.hypot(ux, vy);
      if (spd < 0.06 || p.age <= 0 || p.x < 0 || p.x > w || p.y < 0 || p.y > h) {
        p.x = Math.random() * w;
        p.y = Math.random() * h;
        p.age = 35 + Math.random() * 55;
        continue;
      }
      const nx = p.x + ux * dtScale;
      const ny = p.y + vy * dtScale;
      ctx.moveTo(p.x, p.y);
      ctx.lineTo(nx, ny);
      p.x = nx;
      p.y = ny;
      p.age -= dtScale;
    }
    ctx.stroke();
    wxAnim.rafId = requestAnimationFrame(step);
  };
  wxAnim.rafId = requestAnimationFrame(step);
}

async function ensureRegionalWeatherMeta(forceRefresh = false) {
  if (wxAnim.regMetaLoading) return wxAnim.regMeta;
  const ageMs = Date.now() - (wxAnim.regMetaFetchedMs || 0);
  if (!forceRefresh && wxAnim.regMeta !== undefined && ageMs < 300_000) return wxAnim.regMeta;
  wxAnim.regMetaLoading = true;
  if (!wxAnim.regStepCache) wxAnim.regStepCache = new Map();
  if (!wxAnim.regStepLoading) wxAnim.regStepLoading = new Set();
  try {
    const resp = await fetch(apiUrl('api/v1/weather/regional/meta'));
    if (resp.ok) {
      const nextMeta = await resp.json();
      const prevIssued = wxAnim.regMeta?.issued_utc || '';
      wxAnim.regMeta = nextMeta;
      wxAnim.regMetaFetchedMs = Date.now();
      if (prevIssued && nextMeta?.issued_utc && nextMeta.issued_utc !== prevIssued) {
        wxAnim.regStepCache.clear();
        wxAnim.regStepLoading.clear();
      }
    } else if (wxAnim.regMeta === undefined) {
      wxAnim.regMeta = null;
    }
  } catch (_) {
    if (wxAnim.regMeta === undefined) wxAnim.regMeta = null;
  }
  wxAnim.regMetaLoading = false;
  if (wxAnim.regMeta) {
    const br = pickRegionalStepBracket(wxAnim.regMeta);
    if (br) {
      if (!wxAnim.regStepCache.has(br.s0)) ensureRegionalWeatherStep(br.s0);
      if (br.s1 !== br.s0 && !wxAnim.regStepCache.has(br.s1)) ensureRegionalWeatherStep(br.s1);
    }
    if (overlayState.showWeather) renderWeatherOverlay(true);
    else if (overlayState.showFlashFlood) renderFlashFloodOverlay(true);
    if (state.verdictTarget && typeof renderSiteVerdict === 'function') renderSiteVerdict(true);
  }
  return wxAnim.regMeta;
}

async function ensureRegionalWeatherStep(stepMin) {
  if (!wxAnim.regStepCache) wxAnim.regStepCache = new Map();
  if (!wxAnim.regStepLoading) wxAnim.regStepLoading = new Set();
  if (wxAnim.regStepCache.has(stepMin) || wxAnim.regStepLoading.has(stepMin)) return;
  wxAnim.regStepLoading.add(stepMin);
  try {
    const img = new Image();
    img.crossOrigin = 'anonymous';
    await new Promise((resolve, reject) => {
      img.onload = resolve;
      img.onerror = reject;
      const tag = wxAnim.regMeta?.issued_utc ? `?r=${encodeURIComponent(wxAnim.regMeta.issued_utc)}` : '';
      img.src = apiUrl(`api/v1/weather/regional/${stepMin}.png${tag}`);
    });
    const off = document.createElement('canvas');
    off.width = img.width;
    off.height = img.height;
    const octx = off.getContext('2d', { willReadFrequently: true });
    octx.drawImage(img, 0, 0);
    const idata = octx.getImageData(0, 0, img.width, img.height);
    wxAnim.regStepCache.set(stepMin, { width: img.width, height: img.height, data: idata.data });
  } catch (_) {}
  wxAnim.regStepLoading.delete(stepMin);
  if (overlayState.showWeather) renderWeatherOverlay(true);
  else if (overlayState.showFlashFlood) renderFlashFloodOverlay(true);
  if (state.verdictTarget && typeof renderSiteVerdict === 'function') renderSiteVerdict(true);
}

function pickRegionalStepBracket(meta) {
  const steps = Array.isArray(meta?.steps_min) && meta.steps_min.length ? meta.steps_min : null;
  if (!steps || !meta.issued_utc) return null;
  const issuedMs = Date.parse(meta.issued_utc);
  if (!Number.isFinite(issuedMs)) return null;
  const targetMs = typeof getCurrentFrameEpochMs === 'function' ? getCurrentFrameEpochMs() : Date.now();
  const wantMin = (targetMs - issuedMs) / 60_000;
  const minS = steps[0];
  const maxS = steps[steps.length - 1];
  if (wantMin < minS - 20 || wantMin > maxS + 15) return null;
  const clamped = Math.max(minS, Math.min(maxS, wantMin));
  let s0 = minS, s1 = minS;
  for (let i = 0; i < steps.length; i++) {
    if (steps[i] <= clamped) {
      s0 = steps[i];
      s1 = steps[Math.min(steps.length - 1, i + 1)];
    } else break;
  }
  const alpha = s1 > s0 ? Math.max(0, Math.min(1, (clamped - s0) / (s1 - s0))) : 0;
  // Smooth temporal fade at window edges
  let tw = 1.0;
  if (wantMin < minS) tw = Math.max(0, 1.0 - (minS - wantMin) / 20.0);
  else if (wantMin > maxS - 30) tw = Math.max(0, Math.min(1, (maxS + 15 - wantMin) / 45.0));
  return { s0, s1, alpha, tw };
}

function sampleRegionalRainMmHr(lon, lat) {
  const meta = wxAnim.regMeta;
  if (!meta || !Array.isArray(meta.bounds) || meta.bounds.length !== 4) return null;
  const [w, s, e, n] = meta.bounds;
  if (lon < w || lon > e || lat < s || lat > n) return null;
  const br = pickRegionalStepBracket(meta);
  if (!br || br.tw <= 0.001) return null;
  const tex0 = wxAnim.regStepCache?.get(br.s0);
  const tex1 = br.s1 !== br.s0 ? wxAnim.regStepCache?.get(br.s1) : tex0;
  if (!tex0) ensureRegionalWeatherStep(br.s0);
  if (br.s1 !== br.s0 && !tex1) ensureRegionalWeatherStep(br.s1);
  const texA = tex0 || tex1;
  if (!texA) return null;
  const maxMm = Number(meta.max_mm_hr || 60.0);
  const sampleOne = (tex) => {
    const tw = tex.width, th = tex.height, td = tex.data;
    const cf = Math.max(0, Math.min(tw - 1, ((lon - w) / (e - w)) * tw - 0.5));
    const rf = Math.max(0, Math.min(th - 1, ((n - lat) / (n - s)) * th - 0.5));
    const c0 = Math.floor(cf), c1 = Math.min(tw - 1, c0 + 1);
    const r0 = Math.floor(rf), r1 = Math.min(th - 1, r0 + 1);
    const tx = cf - c0, ty = rf - r0;
    const v00 = td[(r0 * tw + c0) * 4];
    const v10 = td[(r0 * tw + c1) * 4];
    const v01 = td[(r1 * tw + c0) * 4];
    const v11 = td[(r1 * tw + c1) * 4];
    const b = v00 * (1 - tx) * (1 - ty) + v10 * tx * (1 - ty) + v01 * (1 - tx) * ty + v11 * tx * ty;
    const f = b / 255.0;
    return f * f * maxMm;
  };
  let mmHr = sampleOne(texA);
  if (tex0 && tex1 && tex0 !== tex1 && br.alpha > 0.001) {
    mmHr = sampleOne(tex0) * (1 - br.alpha) + sampleOne(tex1) * br.alpha;
  }
  const fDeg = 1.5;
  const dx = Math.min(lon - w, e - lon);
  const dy = Math.min(lat - s, n - lat);
  const wx = dx >= fDeg ? 1.0 : 0.5 * (1.0 - Math.cos(Math.PI * dx / fDeg));
  const wy = dy >= fDeg ? 1.0 : 0.5 * (1.0 - Math.cos(Math.PI * dy / fDeg));
  return { mmHr, weight: wx * wy * br.tw };
}

async function ensureGlobalWeatherMeta() {
  ensureRegionalWeatherMeta();
  if (wxAnim.meta || wxAnim.metaLoading) return wxAnim.meta;
  wxAnim.metaLoading = true;
  try {
    const resp = await fetch(apiUrl('api/v1/weather/global/meta'));
    if (resp.ok) {
      wxAnim.meta = await resp.json();
    }
  } catch (_) {}
  wxAnim.metaLoading = false;
  if (wxAnim.meta) {
    if (wxAnim.meta.replay_now_utc) {
      const rMs = Date.parse(wxAnim.meta.replay_now_utc);
      if (Number.isFinite(rMs)) {
        state.startEpochMs = rMs;
        if (Array.isArray(state.frames) && state.frames.length) {
          let zIdx = 0;
          for (let i = 0; i < state.frames.length; i++) {
            if (Math.abs((state.frames[i]?.time_s || 0)) < Math.abs((state.frames[zIdx]?.time_s || 0))) zIdx = i;
          }
          state.frameIdx = zIdx;
        }
        if (typeof renderForecastSegments === 'function') renderForecastSegments();
        if (typeof updateTimeReadout === 'function') updateTimeReadout();
      }
    }
    const { s0, s1 } = pickGlobalStepBracket(wxAnim.meta);
    if (!wxAnim.stepCache.has(s0)) ensureGlobalWeatherStep(s0);
    if (s1 !== s0 && !wxAnim.stepCache.has(s1)) ensureGlobalWeatherStep(s1);
    if (overlayState.showFlashFlood) renderFlashFloodOverlay(true);
    if (overlayState.showWeather) renderWeatherOverlay(true);
  }
  return wxAnim.meta;
}

async function ensureGlobalWeatherStep(stepH) {
  if (wxAnim.stepCache.has(stepH) || wxAnim.stepLoading.has(stepH)) return;
  wxAnim.stepLoading.add(stepH);
  try {
    const img = new Image();
    img.crossOrigin = 'anonymous';
    await new Promise((resolve, reject) => {
      img.onload = resolve;
      img.onerror = reject;
      const runTag = wxAnim.meta?.run_utc ? `?r=${encodeURIComponent(wxAnim.meta.run_utc)}` : '';
      img.src = apiUrl(`api/v1/weather/global/${stepH}.png${runTag}`);
    });
    const off = document.createElement('canvas');
    off.width = img.width;
    off.height = img.height;
    const octx = off.getContext('2d', { willReadFrequently: true });
    octx.drawImage(img, 0, 0);
    const idata = octx.getImageData(0, 0, img.width, img.height);
    wxAnim.stepCache.set(stepH, { width: img.width, height: img.height, data: idata.data });
  } catch (_) {}
  wxAnim.stepLoading.delete(stepH);
  if (overlayState.showFlashFlood) renderFlashFloodOverlay(true);
  if (overlayState.showWeather) renderWeatherOverlay(true);
  const rainEl = $('lm-rain');
  if (rainEl && typeof computeViewportAvgRainMmHr === 'function') {
    rainEl.textContent = fmtRain(computeViewportAvgRainMmHr(), 1);
  }
}

function pickGlobalStepBracket(meta) {
  const steps = Array.isArray(meta?.steps_h) && meta.steps_h.length ? meta.steps_h : [0];
  const runMs = Date.parse(meta.run_utc || '') || Date.now();
  const targetMs = typeof getCurrentFrameEpochMs === 'function' ? getCurrentFrameEpochMs() : Date.now();
  const wantH = Math.max(steps[0], Math.min(steps[steps.length - 1], (targetMs - runMs) / 3600000));
  let s0 = steps[0];
  let s1 = steps[0];
  for (let i = 0; i < steps.length; i++) {
    if (steps[i] <= wantH) {
      s0 = steps[i];
      s1 = steps[Math.min(steps.length - 1, i + 1)];
    } else {
      break;
    }
  }
  const alpha = s1 > s0 ? Math.max(0, Math.min(1, (wantH - s0) / (s1 - s0))) : 0;
  return { s0, s1, alpha };
}

function pickGlobalStepH(meta) {
  const { s0, s1, alpha } = pickGlobalStepBracket(meta);
  return alpha >= 0.5 ? s1 : s0;
}

function sampleGlobalRainMmHr(lon, lat) {
  if (!wxAnim.meta) return null;
  const { s0, s1, alpha } = pickGlobalStepBracket(wxAnim.meta);
  const tex0 = wxAnim.stepCache.get(s0);
  const tex1 = s1 !== s0 ? wxAnim.stepCache.get(s1) : tex0;
  const texA = tex0 || tex1;
  if (!texA) return null;
  const tpMax = Number(wxAnim.meta.tp3h_max_mm || 60);
  const sampleOne = (tex) => {
    const tw = tex.width;
    const th = tex.height;
    const td = tex.data;
    const lonNorm = ((((lon + 180.0) % 360.0) + 360.0) % 360.0) / 360.0 * tw;
    const latNorm = ((90.0 - Math.max(-90.0, Math.min(90.0, lat))) / 180.0) * (th - 1);
    const c0 = Math.floor(lonNorm) % tw;
    const c1 = (c0 + 1) % tw;
    const r0 = Math.min(th - 1, Math.max(0, Math.floor(latNorm)));
    const r1 = Math.min(th - 1, r0 + 1);
    const tx = lonNorm - Math.floor(lonNorm);
    const ty = latNorm - r0;
    const i00 = (r0 * tw + c0) * 4;
    const i10 = (r0 * tw + c1) * 4;
    const i01 = (r1 * tw + c0) * 4;
    const i11 = (r1 * tw + c1) * 4;
    const w00 = (1 - tx) * (1 - ty), w10 = tx * (1 - ty), w01 = (1 - tx) * ty, w11 = tx * ty;
    const bB = td[i00 + 2] * w00 + td[i10 + 2] * w10 + td[i01 + 2] * w01 + td[i11 + 2] * w11;
    const f = bB / 255.0;
    return (f * f * tpMax) / 3.0;
  };
  let baseMm = sampleOne(texA);
  if (tex0 && tex1 && tex0 !== tex1 && alpha > 0.001) {
    baseMm = sampleOne(tex0) * (1 - alpha) + sampleOne(tex1) * alpha;
  }
  const reg = sampleRegionalRainMmHr(lon, lat);
  if (reg && reg.weight > 0.001) {
    return reg.mmHr * reg.weight + baseMm * (1 - reg.weight);
  }
  return baseMm;
}

function getFfiNeighborSteps(meta, s0) {
  const steps = Array.isArray(meta?.steps_h) && meta.steps_h.length ? meta.steps_h : [s0];
  const idx = steps.indexOf(s0);
  if (idx > 0 && idx < steps.length - 1) {
    const dtPrev = steps[idx] - steps[idx - 1];
    const dtNext = steps[idx + 1] - steps[idx];
    if (dtPrev > 0 && dtPrev <= 1.5 && dtNext > 0 && dtNext <= 1.5) {
      return { sPrev: steps[idx - 1], sNext: steps[idx + 1], isHourly3h: true };
    }
  }
  return { sPrev: null, sNext: null, isHourly3h: false };
}

function sampleFlashFloodIndex(lon, lat) {
  if (!wxAnim.meta) return null;
  const { s0, s1, alpha } = pickGlobalStepBracket(wxAnim.meta);
  const tex0 = wxAnim.stepCache.get(s0);
  const tex1 = s1 !== s0 ? wxAnim.stepCache.get(s1) : tex0;
  const texA = tex0 || tex1;
  if (!texA) return null;
  const tpMax = Number(wxAnim.meta.tp3h_max_mm || 60);
  const sampleOne = (tex) => {
    const tw = tex.width;
    const th = tex.height;
    const td = tex.data;
    const lonNorm = ((((lon + 180.0) % 360.0) + 360.0) % 360.0) / 360.0 * tw;
    const latNorm = ((90.0 - Math.max(-90.0, Math.min(90.0, lat))) / 180.0) * (th - 1);
    const c0 = Math.floor(lonNorm) % tw;
    const c1 = (c0 + 1) % tw;
    const r0 = Math.min(th - 1, Math.max(0, Math.floor(latNorm)));
    const r1 = Math.min(th - 1, r0 + 1);
    const tx = lonNorm - Math.floor(lonNorm);
    const ty = latNorm - r0;
    const i00 = (r0 * tw + c0) * 4;
    const i10 = (r0 * tw + c1) * 4;
    const i01 = (r1 * tw + c0) * 4;
    const i11 = (r1 * tw + c1) * 4;
    const w00 = (1 - tx) * (1 - ty), w10 = tx * (1 - ty), w01 = (1 - tx) * ty, w11 = tx * ty;
    const bB = td[i00 + 2] * w00 + td[i10 + 2] * w10 + td[i01 + 2] * w01 + td[i11 + 2] * w11;
    const f = bB / 255.0;
    return (f * f * tpMax) / 3.0;
  };
  const p0 = sampleOne(texA);
  const p1h = (tex0 && tex1 && tex0 !== tex1 && alpha > 0.001)
    ? p0 * (1 - alpha) + sampleOne(tex1) * alpha
    : p0;
  const { sPrev, sNext, isHourly3h } = getFfiNeighborSteps(wxAnim.meta, s0);
  const texPrev = isHourly3h ? wxAnim.stepCache.get(sPrev) : null;
  const texNext = isHourly3h ? wxAnim.stepCache.get(sNext) : null;
  const p3h = (texPrev && texNext)
    ? sampleOne(texPrev) + p0 + sampleOne(texNext)
    : p1h * 3.0;
  // Tropical flash-flood index: Watch >= 1.0 (15 mm/hr or 35 mm/3hr), Warning >= 1.5 (22.5 mm/hr or 52.5 mm/3hr)
  return Math.max(p1h / 15.0, p3h / 35.0);
}

function clearFlashFloodMarkers() {
  if (overlayState.activeFfrPopup) {
    try { overlayState.activeFfrPopup.remove(); } catch (_) {}
    overlayState.activeFfrPopup = null;
  }
  for (const mk of overlayState.ffrMarkers) {
    try { mk.remove(); } catch (_) {}
  }
  overlayState.ffrMarkers = [];
  overlayState.ffrMarkerKey = '';
}

function classifyFlashFloodLand(lon, lat) {
  // Zoom-invariant terrain conditioning using loaded catchment DEMs (no viewport/vector-tile queries)
  let inBasin = false;
  let demElev = null;
  if (state.liveOverlays && state.liveOverlays.size > 0) {
    for (const ov of state.liveOverlays.values()) {
      const m = ov?.grid?.metadata;
      if (!m || !Array.isArray(m.wgs84_bounds)) continue;
      const [minLon, minLat, maxLon, maxLat] = m.wgs84_bounds;
      if (lon < minLon || lon > maxLon || lat < minLat || lat > maxLat) continue;
      const col = Math.floor(((lon - minLon) / Math.max(1e-9, maxLon - minLon)) * m.cols);
      const row = Math.floor(((maxLat - lat) / Math.max(1e-9, maxLat - minLat)) * m.rows);
      if (col >= 0 && col < m.cols && row >= 0 && row < m.rows) {
        const idx = row * m.cols + col;
        if (m.active_mask && m.active_mask[idx]) {
          inBasin = true;
          if (m.elevation_m && Number.isFinite(m.elevation_m[idx])) {
            demElev = m.elevation_m[idx];
          }
          break;
        }
      }
    }
  }
  if (demElev !== null) {
    if (demElev > 350 && !inBasin) return { allowed: false, ffg: 14.5 };
    if (demElev <= 150) return { allowed: true, ffg: 8.0 };
    return { allowed: true, ffg: 10.0 };
  }
  return { allowed: true, ffg: 8.5 };
}

// Unified SOTA tropical Flash Flood Guidance (FFG) tier evaluator.
// Applies Areal Reduction Factor (ARF = 0.65) for coarse 0.25-deg global NWP vs 1.0 for 5.5 km radar / point gauges.
function evaluateFlashFloodTier(p1h, p3h, lon, lat, isCoarseGlobal = false) {
  const land = classifyFlashFloodLand(lon, lat);
  if (!land.allowed) return null;
  const arf = isCoarseGlobal ? 0.65 : 1.0;
  // Terrain multiplier: urban/lowland 1.0x, rural/foothills 1.2x
  const tMult = land.ffg >= 10.0 ? 1.2 : 1.0;
  const watch1h = 18.0 * arf * tMult;
  const watch3h = 40.0 * arf * tMult;
  const warn1h = 30.0 * arf * tMult;
  const warn3h = 60.0 * arf * tMult;
  const ffi = Math.max(p1h / watch1h, p3h / watch3h);
  if (ffi < 1.0) return null;
  const isWarn = p1h >= warn1h || p3h >= warn3h;
  return { ffi, tier: isWarn ? 'warning' : 'watch' };
}

function detectRegionalRadarAlerts() {
  const meta = wxAnim.regMeta;
  if (!meta || !Array.isArray(meta.bounds) || meta.bounds.length !== 4) return null;
  const br = pickRegionalStepBracket(meta);
  if (!br || br.tw < 0.25) return null;
  const tex0 = wxAnim.regStepCache?.get(br.s0);
  const tex1 = br.s1 !== br.s0 ? wxAnim.regStepCache?.get(br.s1) : tex0;
  if (!tex0) ensureRegionalWeatherStep(br.s0);
  if (br.s1 !== br.s0 && !tex1) ensureRegionalWeatherStep(br.s1);
  const texA = tex0 || tex1;
  if (!texA) return null;

  const [rw, rs, re, rn] = meta.bounds;
  const tw = texA.width, th = texA.height;
  const maxMm = Number(meta.max_mm_hr || 60.0);
  const blend = Boolean(tex0 && tex1 && tex0 !== tex1 && br.alpha > 0.001);
  const minByte = Math.floor(Math.sqrt(16.0 / Math.max(1e-6, maxMm)) * 255.0);
  const dA = texA.data;
  const d0 = blend ? tex0.data : null;
  const d1 = blend ? tex1.data : null;

  // Full-domain stride-1 scan (zoom- and viewport-invariant, < 1 ms via byte threshold)
  const hits = [];
  for (let r = 0; r < th; r++) {
    const lat = rn - ((r + 0.5) / th) * (rn - rs);
    const rowOff = r * tw;
    for (let c = 0; c < tw; c++) {
      const pi = (rowOff + c) * 4;
      if (blend) {
        const b0 = d0[pi], b1 = d1[pi];
        if (b0 < minByte && b1 < minByte) continue;
        const fa = b0 / 255.0;
        const fb = b1 / 255.0;
        const p1h = (fa * fa * (1 - br.alpha) + fb * fb * br.alpha) * maxMm;
        if (p1h < 16.0) continue;
        const lon = rw + ((c + 0.5) / tw) * (re - rw);
        const ev = evaluateFlashFloodTier(p1h, p1h * 1.8, lon, lat, false);
        if (!ev) continue;
        hits.push({ lat, lon, p1h, p3h: p1h * 1.8, ffi: ev.ffi, tier: ev.tier });
      } else {
        const b0 = dA[pi];
        if (b0 < minByte) continue;
        const f0 = b0 / 255.0;
        const p1h = f0 * f0 * maxMm;
        if (p1h < 16.0) continue;
        const lon = rw + ((c + 0.5) / tw) * (re - rw);
        const ev = evaluateFlashFloodTier(p1h, p1h * 1.8, lon, lat, false);
        if (!ev) continue;
        hits.push({ lat, lon, p1h, p3h: p1h * 1.8, ffi: ev.ffi, tier: ev.tier });
      }
    }
  }
  if (!hits.length) return [];
  hits.sort((a, b) => b.ffi - a.ffi);
  const used = new Uint8Array(hits.length);
  const alerts = [];
  for (let i = 0; i < hits.length; i++) {
    if (used[i]) continue;
    used[i] = 1;
    const seed = hits[i];
    const cosLat = Math.max(0.2, Math.cos(seed.lat * Math.PI / 180));
    let cnt = 1, maxDistKm = 0, peakFfi = seed.ffi, peakMmHr = seed.p1h, peakP3h = seed.p3h, tier = seed.tier;
    for (let j = i + 1; j < hits.length; j++) {
      if (used[j]) continue;
      const dKm = Math.hypot((hits[j].lat - seed.lat) * 111.32, (hits[j].lon - seed.lon) * 111.32 * cosLat);
      if (dKm <= 18.0) {
        used[j] = 1;
        cnt++;
        if (dKm > maxDistKm) maxDistKm = dKm;
        if (hits[j].ffi > peakFfi) peakFfi = hits[j].ffi;
        if (hits[j].p1h > peakMmHr) peakMmHr = hits[j].p1h;
        if (hits[j].p3h > peakP3h) peakP3h = hits[j].p3h;
        if (hits[j].tier === 'warning') tier = 'warning';
      }
    }
    if (cnt < 3 && peakMmHr < 26.0) continue;
    alerts.push({
      lat: seed.lat,
      lon: seed.lon,
      source: 'radar-5km',
      peakFfi,
      peakMmHr,
      peakP3h,
      radiusKm: Math.max(10, Math.min(28, maxDistKm + 9)),
      tier,
    });
  }
  return alerts.slice(0, 12);
}

function detectFlashFloodAlerts(tex, tex1, texPrev, texNext, alpha, tpMax) {
  const regAlerts = detectRegionalRadarAlerts();
  if (regAlerts !== null) return regAlerts;
  if (!tex) return [];
  const tw = tex.width;
  const th = tex.height;
  const td = tex.data;
  const td1 = tex1 && tex1 !== tex && alpha > 0.001 && tex1.width === tw && tex1.height === th ? tex1.data : null;
  const tdPrev = texPrev && texPrev.width === tw && texPrev.height === th ? texPrev.data : null;
  const tdNext = texNext && texNext.width === tw && texNext.height === th ? texNext.data : null;
  const oneMinusAlpha = 1 - alpha;

  // Scan full catalog domain if present, otherwise full global grid (zoom-invariant, cached per time step)
  let minLat = -65, maxLat = 70, minLon = -180, maxLon = 180;
  if (Array.isArray(state.catalogBoundaries) && state.catalogBoundaries.length) {
    let bMinLat = 90, bMaxLat = -90, bMinLon = 180, bMaxLon = -180;
    for (const bnd of state.catalogBoundaries) {
      if (Array.isArray(bnd.bbox) && bnd.bbox.length === 4) {
        if (bnd.bbox[0] < bMinLon) bMinLon = bnd.bbox[0];
        if (bnd.bbox[1] < bMinLat) bMinLat = bnd.bbox[1];
        if (bnd.bbox[2] > bMaxLon) bMaxLon = bnd.bbox[2];
        if (bnd.bbox[3] > bMaxLat) bMaxLat = bnd.bbox[3];
      }
    }
    if (bMinLat < bMaxLat && bMinLon < bMaxLon) {
      minLat = Math.max(-80, bMinLat - 1.0);
      maxLat = Math.min(80, bMaxLat + 1.0);
      minLon = Math.max(-180, bMinLon - 1.0);
      maxLon = Math.min(180, bMaxLon + 1.0);
    }
  }

  const rStart = Math.max(0, Math.min(th - 1, Math.floor(((90.0 - maxLat) / 180.0) * (th - 1))));
  const rEnd = Math.max(0, Math.min(th - 1, Math.ceil(((90.0 - minLat) / 180.0) * (th - 1))));
  const cStart = Math.floor((((minLon + 180.0) % 360.0) + 360.0) % 360.0 / 360.0 * tw);
  const nCols = Math.min(tw, Math.ceil(((maxLon - minLon) / 360.0) * tw) + 1);
  const nRows = rEnd - rStart + 1;
  if (nRows <= 0 || nCols <= 0) return [];

  const minByte1h = Math.floor(Math.sqrt(Math.min(1.0, (7.0 * 3.0) / Math.max(1e-6, tpMax))) * 255.0);
  const ffiGrid = new Float32Array(nRows * nCols);
  const p1Grid = new Float32Array(nRows * nCols);
  const p3Grid = new Float32Array(nRows * nCols);
  const active = new Uint8Array(nRows * nCols);

  for (let dr = 0; dr < nRows; dr++) {
    const r = rStart + dr;
    const rowOff = r * tw;
    const gRow = dr * nCols;
    for (let dc = 0; dc < nCols; dc++) {
      const c = (cStart + dc) % tw;
      const bi = (rowOff + c) * 4 + 2;
      const b0 = td[bi];
      if (b0 < minByte1h && (!td1 || td1[bi] < minByte1h) && (!tdPrev || tdPrev[bi] < minByte1h) && (!tdNext || tdNext[bi] < minByte1h)) {
        continue;
      }
      const f0 = b0 / 255.0;
      const p0 = (f0 * f0 * tpMax) / 3.0;
      let p1h = p0;
      if (td1) {
        const f1 = td1[bi] / 255.0;
        p1h = p0 * oneMinusAlpha + ((f1 * f1 * tpMax) / 3.0) * alpha;
      }
      let p3h = p1h * 3.0;
      if (tdPrev && tdNext) {
        const fp = tdPrev[bi] / 255.0;
        const fn = tdNext[bi] / 255.0;
        p3h = ((fp * fp + fn * fn) * tpMax) / 3.0 + p0;
      }
      if (p1h >= 10.0 || p3h >= 22.0) {
        const lat = 90.0 - (r / (th - 1)) * 180.0;
        let lon = (c / tw) * 360.0 - 180.0;
        while (lon < minLon - 180) lon += 360;
        while (lon > maxLon + 180) lon -= 360;
        const ev = evaluateFlashFloodTier(p1h, p3h, lon, lat, true);
        if (ev) {
          const gi = gRow + dc;
          ffiGrid[gi] = ev.ffi;
          p1Grid[gi] = p1h;
          p3Grid[gi] = p3h;
          active[gi] = 1;
        }
      }
    }
  }

  const visited = new Uint8Array(nRows * nCols);
  const alerts = [];
  const queue = [];
  for (let dr = 0; dr < nRows; dr++) {
    for (let dc = 0; dc < nCols; dc++) {
      const start = dr * nCols + dc;
      if (!active[start] || visited[start]) continue;
      visited[start] = 1;
      queue.length = 0;
      queue.push(start);
      let head = 0;
      let wSum = 0, latSum = 0, lonSum = 0;
      let peakFfi = 0, peakMmHr = 0, peakP3h = 0;
      const cells = [];

      while (head < queue.length) {
        const cur = queue[head++];
        const cr = Math.floor(cur / nCols);
        const cc = cur - cr * nCols;
        const ffi = ffiGrid[cur];
        const rAbs = rStart + cr;
        const cAbs = (cStart + cc) % tw;
        const lat = 90.0 - (rAbs / (th - 1)) * 180.0;
        let lon = (cAbs / tw) * 360.0 - 180.0;
        while (lon < minLon - 180) lon += 360;
        while (lon > maxLon + 180) lon -= 360;
        const wt = ffi * ffi;
        wSum += wt;
        latSum += lat * wt;
        lonSum += lon * wt;
        if (ffi > peakFfi) peakFfi = ffi;
        if (p1Grid[cur] > peakMmHr) peakMmHr = p1Grid[cur];
        if (p3Grid[cur] > peakP3h) peakP3h = p3Grid[cur];
        cells.push([lat, lon]);

        for (let nr = cr - 1; nr <= cr + 1; nr++) {
          if (nr < 0 || nr >= nRows) continue;
          for (let nc = cc - 1; nc <= cc + 1; nc++) {
            if (nc < 0 || nc >= nCols) continue;
            const ni = nr * nCols + nc;
            if (active[ni] && !visited[ni]) {
              visited[ni] = 1;
              queue.push(ni);
            }
          }
        }
      }

      const cLat = latSum / Math.max(1e-6, wSum);
      const cLon = lonSum / Math.max(1e-6, wSum);
      const cosLat = Math.max(0.2, Math.cos(cLat * Math.PI / 180));
      let maxDistKm = 0;
      for (const [lat, lon] of cells) {
        const dKm = Math.hypot((lat - cLat) * 111.32, (lon - cLon) * 111.32 * cosLat);
        if (dKm > maxDistKm) maxDistKm = dKm;
      }
      const radiusKm = Math.max(22, Math.min(85, maxDistKm + 16));
      alerts.push({
        lat: cLat,
        lon: cLon,
        peakFfi,
        peakMmHr,
        peakP3h,
        radiusKm,
        cells: cells.length,
        tier: peakFfi >= 1.2 ? 'warning' : 'watch',
      });
    }
  }

  alerts.sort((a, b) => b.peakFfi - a.peakFfi);
  return alerts.slice(0, 12);
}

function resolveFlashFloodIbf(a) {
  const rawIbf = typeof a?.ibfTier === 'string'
    ? a.ibfTier.toLowerCase()
    : (typeof a?.ibf_tier === 'string' ? a.ibf_tier.toLowerCase() : '');
  const rawSev = typeof a?.severity === 'string' ? a.severity.toLowerCase() : '';
  const rawTier = typeof a?.tier === 'string' ? a.tier.toLowerCase() : '';
  let ibfTier = 'yellow';
  if (rawIbf === 'red' || rawIbf === 'amber' || rawIbf === 'yellow') {
    ibfTier = rawIbf;
  } else if (rawSev === 'danger') {
    ibfTier = 'red';
  } else if (rawSev === 'warning') {
    ibfTier = 'amber';
  } else if (rawSev === 'advisory') {
    ibfTier = 'yellow';
  } else if (rawTier === 'warning') {
    ibfTier = 'red';
  } else {
    ibfTier = 'yellow';
  }
  const severity = ibfTier === 'red' ? 'danger' : (ibfTier === 'amber' ? 'warning' : 'advisory');
  const label = ibfTier === 'red' ? 'Red Emergency' : (ibfTier === 'amber' ? 'Amber Warning' : 'Yellow Advisory');
  const shortLabel = ibfTier === 'red' ? 'Emergency' : (ibfTier === 'amber' ? 'Warning' : 'Advisory');
  const hydroEscalated = Boolean(a?.hydroEscalated ?? a?.hydro_escalated);
  return { ibfTier, severity, label, shortLabel, hydroEscalated };
}

function cleanFlashFloodPlaceName(raw) {
  return String(raw || '')
    .replace(/\s*\((?:RHN|F1|F2|F3|JPS|GSM|RF)\)\s*/gi, ' ')
    .replace(/\s{2,}/g, ' ')
    .replace(/\s+,/g, ',')
    .trim();
}

function buildFlashFloodPopupHtml(a) {
  const ibf = resolveFlashFloodIbf(a);
  const accent = ibf.ibfTier === 'red' ? '#dc2626' : (ibf.ibfTier === 'amber' ? '#ea580c' : '#a16207');
  const softBg = ibf.ibfTier === 'red' ? '#fef2f2' : (ibf.ibfTier === 'amber' ? '#fff7ed' : '#fefce8');
  const softBdr = ibf.ibfTier === 'red' ? '#fecaca' : (ibf.ibfTier === 'amber' ? '#fed7aa' : '#fde047');
  const title = `Flash Flood ${ibf.label}`;
  const driverTag = a.triggerLabel || (a.source === 'obs' ? 'Observed Gauge' : (a.source === 'radar-5km' ? '1h Cloudburst' : 'Forecast Rain'));
  const ibiVal = Number(a.ibiScore ?? a.ibi_score);
  const tooltipParts = [`FFI ${Number(a.peakFfi || 0).toFixed(2)}`];
  if (Number.isFinite(ibiVal) && ibiVal > 0) tooltipParts.push(`IBI ${ibiVal.toFixed(2)}`);
  const hydroPillHtml = ibf.hydroEscalated
    ? '<span style="font-size:9px;font-weight:700;color:#334155;background:#e2e8f0;border:1px solid #cbd5e1;padding:1px 6px;border-radius:999px;white-space:nowrap;">Hydro escalated</span>'
    : '';
  const place = cleanFlashFloodPlaceName(a.label) || `${a.lat.toFixed(3)}°, ${a.lon.toFixed(3)}°`;
  const activeMs = typeof getCurrentFrameEpochMs === 'function' ? getCurrentFrameEpochMs() : Date.now();
  const isNearNow = Math.abs(activeMs - Date.now()) <= 30 * 60_000;
  const fmtClock = (ms) => {
    const d = new Date(ms);
    let h = d.getHours();
    const m = d.getMinutes();
    const ap = h >= 12 ? 'PM' : 'AM';
    h = h % 12 || 12;
    return m === 0 ? `${h} ${ap}` : `${h}:${String(m).padStart(2, '0')} ${ap}`;
  };
  const validShort = fmtClock(activeMs);

  const peakMm = Number(a.peakMmHr || 0);
  const trig = a.trigger || '1h';
  const isAccumTrig = trig === '6h' || trig === '12h' || trig === '24h';
  const totalLabel = isAccumTrig ? `${trig.toUpperCase()} Total` : '3h Total';
  const totalVal = isAccumTrig ? Number(a.triggerMm || a.peak24h || a.peak6h || a.peakP3h || 0) : Number(a.peakP3h || 0);
  const rateWord = peakMm >= 60 ? 'Very Heavy' : (peakMm >= 31 ? 'Heavy' : (peakMm >= 20 ? 'Moderate-Heavy' : 'Moderate'));

  // Build 7-hour storm timeline (-2h .. +4h around active frame: 2h context + 4h outlook)
  const slots = [];
  const cosLat = Math.max(0.2, Math.cos(a.lat * Math.PI / 180));
  const matchKm = Math.max(28, (a.radiusKm || 16) * 1.5);
  const srvFrames = overlayState.serverAlerts?.frames || [];
  const regMeta = wxAnim.regMeta;
  const regIssuedMs = regMeta?.issued_utc ? Date.parse(regMeta.issued_utc) : NaN;
  const regBounds = Array.isArray(regMeta?.bounds) && regMeta.bounds.length === 4 ? regMeta.bounds : null;
  const regMaxMm = Number(regMeta?.max_mm_hr || 60.0);

  const sampleRegStepAt = (stepMin) => {
    const tex = wxAnim.regStepCache?.get(stepMin);
    if (!tex || !regBounds) return null;
    const [rw, rs, re, rn] = regBounds;
    if (a.lon < rw || a.lon > re || a.lat < rs || a.lat > rn) return null;
    const c = Math.max(0, Math.min(tex.width - 1, Math.floor(((a.lon - rw) / (re - rw)) * tex.width)));
    const r = Math.max(0, Math.min(tex.height - 1, Math.floor(((rn - a.lat) / (rn - rs)) * tex.height)));
    let mx = 0;
    for (let dr = -1; dr <= 1; dr++) {
      const rr = Math.max(0, Math.min(tex.height - 1, r + dr));
      for (let dc = -1; dc <= 1; dc++) {
        const cc = Math.max(0, Math.min(tex.width - 1, c + dc));
        const b = tex.data[(rr * tex.width + cc) * 4];
        if (b > mx) mx = b;
      }
    }
    const f = mx / 255.0;
    return f * f * regMaxMm;
  };

  for (let off = -2; off <= 4; off++) {
    const tMs = activeMs + off * 3600_000;
    let mm = off === 0 ? peakMm : 0;
    if (off !== 0 && srvFrames.length) {
      let bestFr = null, bestDt = 35 * 60_000;
      for (const fr of srvFrames) {
        const dt = Math.abs((fr.valid_ms || 0) - tMs);
        if (dt < bestDt) { bestDt = dt; bestFr = fr; }
      }
      if (bestFr && Array.isArray(bestFr.alerts)) {
        for (const al of bestFr.alerts) {
          const dKm = Math.hypot((al.lat - a.lat) * 111.32, (al.lon - a.lon) * 111.32 * cosLat);
          if (dKm <= matchKm && Number(al.peak_mm_hr || 0) > mm) {
            mm = Number(al.peak_mm_hr || 0);
          }
        }
      }
    }
    if (off !== 0 && Number.isFinite(regIssuedMs) && Array.isArray(regMeta?.steps_min)) {
      const wantMin = (tMs - regIssuedMs) / 60_000;
      let bestSm = null, bestDiff = 35;
      for (const sm of regMeta.steps_min) {
        const diff = Math.abs(sm - wantMin);
        if (diff < bestDiff) { bestDiff = diff; bestSm = sm; }
      }
      if (bestSm !== null) {
        const rMm = sampleRegStepAt(bestSm);
        if (rMm !== null && rMm > mm) mm = rMm;
      }
    }
    slots.push({ off, tMs, mm });
  }

  // Plain-English timing banner — only shown for affirmative incoming/intensifying/continuing signals
  const curMm = slots[2].mm;
  const futurePeak = slots.slice(3).reduce((best, s) => (s.mm > best.mm ? s : best), { off: 0, tMs: activeMs, mm: 0 });
  let headline = '';
  if (a.incomingMin && a.incomingMin > 0) {
    headline = `Heavy rain arriving in ~${a.incomingMin} min`;
  } else if (futurePeak.mm > curMm * 1.12 && futurePeak.mm >= 20) {
    headline = `Intensifying · Peak expected ~${fmtClock(futurePeak.tMs)}`;
  } else if (futurePeak.mm >= 20) {
    headline = `Heavy rain continues through ${fmtClock(futurePeak.tMs)}`;
  }
  const headlineHtml = headline
    ? `<div style="background:${softBg};border:1px solid ${softBdr};border-radius:7px;padding:5px 9px;margin-bottom:8px;display:flex;align-items:center;justify-content:space-between;gap:6px;"><span style="font-size:11px;font-weight:600;color:#1e293b;">${_escShelter(headline)}</span><span style="font-size:10px;font-weight:600;color:#64748b;white-space:nowrap;">${_escShelter(validShort)}</span></div>`
    : '';

  // Hero SVG 7-bar storm histogram (-2h to +4h)
  const W = 268, H = 82, padL = 6, padR = 6, topY = 14, baseY = 62, chartH = baseY - topY;
  const maxScale = Math.max(40, ...slots.map((s) => s.mm * 1.18));
  const slotW = (W - padL - padR) / slots.length;
  const barW = Math.min(26, slotW * 0.62);
  const yWatch = baseY - Math.min(chartH, (20 / maxScale) * chartH);
  const yWarn = baseY - Math.min(chartH, (31 / maxScale) * chartH);
  const midX = padL + 2 * slotW + slotW * 0.5;
  const barFill = (mm) => (mm >= 31 ? '#dc2626' : (mm >= 20 ? '#f59e0b' : (mm >= 8 ? '#0284c7' : '#94a3b8')));

  let barsSvg = '';
  for (let i = 0; i < slots.length; i++) {
    const s = slots[i];
    const x = padL + i * slotW + (slotW - barW) * 0.5;
    const bh = s.mm >= 0.5 ? Math.max(3.5, (s.mm / maxScale) * chartH) : 2;
    const y = baseY - bh;
    const op = s.off < 0 ? ' opacity="0.48"' : '';
    const activeRing = s.off === 0 ? ' stroke="#0f172a" stroke-width="1.3"' : '';
    const cx = x + barW * 0.5;
    barsSvg += `<rect x="${x.toFixed(1)}" y="${y.toFixed(1)}" width="${barW.toFixed(1)}" height="${bh.toFixed(1)}" rx="3.5" fill="${barFill(s.mm)}"${op}${activeRing}><title>${fmtClock(s.tMs)}: ${s.mm.toFixed(1)} mm/hr</title></rect>`;
    if (s.mm >= 8 || s.off === 0) {
      const ly = Math.max(10.5, y - 3);
      barsSvg += `<text x="${cx.toFixed(1)}" y="${ly.toFixed(1)}" text-anchor="middle" font-size="9" font-weight="${s.off === 0 ? '700' : '600'}" fill="${s.off === 0 ? '#0f172a' : '#475569'}">${Math.round(s.mm)}</text>`;
    }
    const tick = s.off === 0 ? (isNearNow ? 'NOW' : fmtClock(s.tMs).replace(' ', '')) : (s.off < 0 ? `${s.off}h` : `+${s.off}h`);
    barsSvg += `<text x="${cx.toFixed(1)}" y="${H - 4}" text-anchor="middle" font-size="8.5" font-weight="${s.off === 0 ? '700' : '500'}" fill="${s.off === 0 ? '#0f172a' : '#64748b'}">${tick}</text>`;
  }

  const accCol = (v, warn, watch) => (v >= warn ? '#dc2626' : (v >= watch ? '#d97706' : '#0f172a'));
  const t3 = Math.max(0, Number(a.peakP3h || 0));
  const t6 = Math.max(t3, Number(a.peak6h || 0));
  const t12 = Math.max(t6, Number(a.peak12h || 0));
  const t24 = Math.max(t12, Number(a.peak24h || 0));

  return `
    <div style="font-family:Inter,system-ui,sans-serif;width:min(280px,calc(100vw - 48px));box-sizing:border-box;color:#0f172a;padding-top:2px;" title="${_escShelter(tooltipParts.join(' · '))}">
      <div style="display:flex;align-items:flex-start;justify-content:space-between;gap:8px;padding-right:16px;margin-bottom:6px;">
        <div style="min-width:0;">
          <div style="font-size:13.5px;font-weight:700;color:${accent};letter-spacing:-0.01em;">⚡ ${title}</div>
          <div style="font-size:11px;color:#475569;margin-top:2px;line-height:1.3;">${_escShelter(place)} · ~${Math.round(a.radiusKm)} km</div>
        </div>
        <div style="display:flex;flex-direction:column;align-items:flex-end;gap:3px;flex-shrink:0;">
          <span style="font-size:9.5px;font-weight:600;color:#334155;background:#f1f5f9;border:1px solid #e2e8f0;padding:2px 7px;border-radius:999px;white-space:nowrap;">${_escShelter(driverTag)}</span>
          ${hydroPillHtml}
        </div>
      </div>

      ${headlineHtml}

      <div style="border:1px solid #e2e8f0;border-radius:8px;padding:6px 6px 2px;background:#ffffff;margin-bottom:8px;">
        <div style="display:flex;align-items:center;justify-content:space-between;padding:0 2px 2px;">
          <span style="font-size:10px;font-weight:600;color:#334155;">Rain Outlook (-2h to +4h)</span>
          <span style="font-size:10.5px;font-weight:700;color:${accent};">${fmtRain(a.peakMmHr, 1)}</span>
        </div>
        <svg viewBox="0 0 ${W} ${H}" width="100%" height="${H}" style="display:block;" role="img" aria-label="6-hour storm intensity histogram">
          <rect x="${padL}" y="${topY - 2}" width="${(midX - padL).toFixed(1)}" height="${(baseY - topY + 2).toFixed(1)}" fill="rgba(148,163,184,0.07)"/>
          <line x1="${padL}" y1="${yWatch.toFixed(1)}" x2="${W - padR}" y2="${yWatch.toFixed(1)}" stroke="#f59e0b" stroke-width="0.9" stroke-dasharray="3 2.5" opacity="0.65"/>
          <line x1="${padL}" y1="${yWarn.toFixed(1)}" x2="${W - padR}" y2="${yWarn.toFixed(1)}" stroke="#dc2626" stroke-width="0.9" stroke-dasharray="3 2.5" opacity="0.55"/>
          <line x1="${padL}" y1="${baseY}" x2="${W - padR}" y2="${baseY}" stroke="#cbd5e1" stroke-width="1"/>
          ${barsSvg}
        </svg>
      </div>

      <div style="display:grid;grid-template-columns:repeat(4,1fr);gap:4px;">
        <div style="background:#f8fafc;border:1px solid #e2e8f0;border-radius:7px;padding:5px 4px;text-align:center;">
          <div style="font-size:12px;font-weight:700;color:${accCol(t3, 60, 40)};white-space:nowrap;">${t3.toFixed(0)} mm</div>
          <div style="font-size:9px;color:#64748b;margin-top:1px;">3h</div>
        </div>
        <div style="background:#f8fafc;border:1px solid #e2e8f0;border-radius:7px;padding:5px 4px;text-align:center;">
          <div style="font-size:12px;font-weight:700;color:${accCol(t6, 110, 75)};white-space:nowrap;">${t6.toFixed(0)} mm</div>
          <div style="font-size:9px;color:#64748b;margin-top:1px;">6h</div>
        </div>
        <div style="background:#f8fafc;border:1px solid #e2e8f0;border-radius:7px;padding:5px 4px;text-align:center;">
          <div style="font-size:12px;font-weight:700;color:${accCol(t12, 150, 110)};white-space:nowrap;">${t12.toFixed(0)} mm</div>
          <div style="font-size:9px;color:#64748b;margin-top:1px;">12h</div>
        </div>
        <div style="background:#f8fafc;border:1px solid #e2e8f0;border-radius:7px;padding:5px 4px;text-align:center;">
          <div style="font-size:12px;font-weight:700;color:${accCol(t24, 250, 150)};white-space:nowrap;">${t24.toFixed(0)} mm</div>
          <div style="font-size:9px;color:#64748b;margin-top:1px;">24h</div>
        </div>
      </div>
    </div>`;
}

function renderFlashFloodMarkers(alerts) {
  const sig = alerts.map((a) => {
    const ibf = resolveFlashFloodIbf(a);
    return `${ibf.ibfTier}:${ibf.hydroEscalated ? 1 : 0}:${a.lat.toFixed(2)},${a.lon.toFixed(2)}:${Number(a.peakFfi || 0).toFixed(1)}`;
  }).join('|');
  if (sig === overlayState.ffrMarkerKey) return;
  clearFlashFloodMarkers();
  overlayState.ffrMarkerKey = sig;
  if (!overlayState.showFlashFlood || !map || !alerts.length) return;

  const boltSvg = '<svg width="11" height="11" viewBox="0 0 24 24" fill="currentColor" aria-hidden="true"><path d="M13 2L4 14h7l-1 8 10-12h-7l1-8z"/></svg>';

  for (const a of alerts) {
    const ibf = resolveFlashFloodIbf(a);
    const el = document.createElement('div');
    el.className = `ffr-pin ffr-${ibf.ibfTier}`;
    el.title = `Flash Flood ${ibf.label}${ibf.hydroEscalated ? ' · Hydro escalated' : ''} · ${fmtRain(a.peakMmHr, 1)}`;
    el.innerHTML = `${boltSvg}<span>${ibf.shortLabel}</span>`;

    el.addEventListener('click', (ev) => {
      ev.stopPropagation();
      if (overlayState.activeFfrPopup) {
        try { overlayState.activeFfrPopup.remove(); } catch (_) {}
      }
      const isCompact = window.innerWidth <= 768;
      const popupOpts = {
        offset: 14,
        closeButton: true,
        maxWidth: isCompact ? 'calc(100vw - 24px)' : '310px',
      };
      if (isCompact) popupOpts.anchor = 'bottom';
      const popup = new maplibregl.Popup(popupOpts)
        .setLngLat([a.lon, a.lat])
        .setHTML(buildFlashFloodPopupHtml(a))
        .addTo(map);
      popup.on('close', () => {
        if (overlayState.activeFfrPopup === popup) overlayState.activeFfrPopup = null;
      });
      overlayState.activeFfrPopup = popup;
      if (isCompact) {
        const viewH = map.getContainer()?.clientHeight || window.innerHeight || 700;
        const popupH = popup.getElement()?.offsetHeight || 295;
        const topSafe = 116;
        const bottomSafe = 104;
        const safeH = Math.max(0, viewH - topSafe - bottomSafe);
        const desiredTop = topSafe + Math.max(0, (safeH - (popupH + 30)) / 2);
        const targetMarkerY = Math.min(viewH - bottomSafe - 18, desiredTop + popupH + 14);
        const yOff = Math.round(targetMarkerY - viewH / 2);
        map.easeTo({ center: [a.lon, a.lat], offset: [0, yOff], duration: 250 });
      }
    });

    const mk = new maplibregl.Marker({ element: el, anchor: 'center' })
      .setLngLat([a.lon, a.lat])
      .addTo(map);
    overlayState.ffrMarkers.push(mk);
  }
}

function ensureGlobalProjCache(gw, gh, w, h, tw, th) {
  const cellCount = gw * gh;
  const ctr = map.getCenter();
  const zoom = map.getZoom();
  const projKey = `${ctr.lng.toFixed(4)}:${ctr.lat.toFixed(4)}:${zoom.toFixed(3)}:${w}x${h}:${tw}x${th}`;
  let pc = wxAnim.projCache;
  if (!pc || pc.key !== projKey || pc.valid.length !== cellCount) {
    if (!pc || pc.valid.length !== cellCount) {
      pc = {
        key: projKey,
        i00: new Uint32Array(cellCount),
        i10: new Uint32Array(cellCount),
        i01: new Uint32Array(cellCount),
        i11: new Uint32Array(cellCount),
        w00: new Float32Array(cellCount),
        w10: new Float32Array(cellCount),
        w01: new Float32Array(cellCount),
        w11: new Float32Array(cellCount),
        valid: new Uint8Array(cellCount),
      };
      wxAnim.projCache = pc;
    } else {
      pc.key = projKey;
    }
    const { i00, i10, i01, i11, w00, w10, w01, w11, valid } = pc;
    const flatNorth = Math.abs(map.getPitch()) < 0.01 && Math.abs(map.getBearing()) < 0.01;
    if (flatNorth) {
      const tl = map.unproject([0, 0]);
      const br = map.unproject([w, h]);
      const lonW = tl.lng;
      const lonSpan = br.lng - tl.lng;
      const toMercY = (latDeg) => {
        const rad = Math.max(-85.0511, Math.min(85.0511, latDeg)) * Math.PI / 180;
        return Math.log(Math.tan(Math.PI / 4 + rad / 2));
      };
      const mercTop = toMercY(tl.lat);
      const mercSpan = toMercY(br.lat) - mercTop;
      const c0Arr = new Uint32Array(gw);
      const c1Arr = new Uint32Array(gw);
      const txArr = new Float32Array(gw);
      for (let gx = 0; gx < gw; gx++) {
        const lng = lonW + ((gx + 0.5) / gw) * lonSpan;
        const lonNorm = ((((lng + 180.0) % 360.0) + 360.0) % 360.0) / 360.0 * tw;
        const c0 = Math.floor(lonNorm) % tw;
        c0Arr[gx] = c0;
        c1Arr[gx] = (c0 + 1) % tw;
        const txRaw = lonNorm - Math.floor(lonNorm);
        txArr[gx] = txRaw * txRaw * (3 - 2 * txRaw);
      }
      for (let gy = 0; gy < gh; gy++) {
        const my = mercTop + ((gy + 0.5) / gh) * mercSpan;
        const lat = (2 * Math.atan(Math.exp(my)) - Math.PI / 2) * 180 / Math.PI;
        const rowBase = gy * gw;
        if (lat > 85.0 || lat < -85.0) {
          valid.fill(0, rowBase, rowBase + gw);
          continue;
        }
        const latNorm = ((90.0 - lat) / 180.0) * (th - 1);
        const r0 = Math.min(th - 1, Math.max(0, Math.floor(latNorm)));
        const r1 = Math.min(th - 1, r0 + 1);
        const tyRaw = latNorm - r0;
        const ty = tyRaw * tyRaw * (3 - 2 * tyRaw);
        const omy = 1 - ty;
        const r0Off = r0 * tw;
        const r1Off = r1 * tw;
        for (let gx = 0; gx < gw; gx++) {
          const gi = rowBase + gx;
          valid[gi] = 1;
          const c0 = c0Arr[gx];
          const c1 = c1Arr[gx];
          const tx = txArr[gx];
          const omx = 1 - tx;
          i00[gi] = (r0Off + c0) * 4;
          i10[gi] = (r0Off + c1) * 4;
          i01[gi] = (r1Off + c0) * 4;
          i11[gi] = (r1Off + c1) * 4;
          w00[gi] = omx * omy;
          w10[gi] = tx * omy;
          w01[gi] = omx * ty;
          w11[gi] = tx * ty;
        }
      }
    } else {
      for (let gy = 0; gy < gh; gy++) {
        const sy = ((gy + 0.5) / gh) * h;
        const rowBase = gy * gw;
        for (let gx = 0; gx < gw; gx++) {
          const gi = rowBase + gx;
          const sx = ((gx + 0.5) / gw) * w;
          const ll = map.unproject([sx, sy]);
          if (ll.lat > 85.0 || ll.lat < -85.0) {
            valid[gi] = 0;
            continue;
          }
          valid[gi] = 1;
          const lonNorm = ((((ll.lng + 180.0) % 360.0) + 360.0) % 360.0) / 360.0 * tw;
          const latNorm = ((90.0 - Math.max(-90.0, Math.min(90.0, ll.lat))) / 180.0) * (th - 1);
          const c0 = Math.floor(lonNorm) % tw;
          const c1 = (c0 + 1) % tw;
          const r0 = Math.min(th - 1, Math.max(0, Math.floor(latNorm)));
          const r1 = Math.min(th - 1, r0 + 1);
          const tx = lonNorm - Math.floor(lonNorm);
          const tyRaw = latNorm - r0;
        const ty = tyRaw * tyRaw * (3 - 2 * tyRaw);
          i00[gi] = (r0 * tw + c0) * 4;
          i10[gi] = (r0 * tw + c1) * 4;
          i01[gi] = (r1 * tw + c0) * 4;
          i11[gi] = (r1 * tw + c1) * 4;
          w00[gi] = (1 - tx) * (1 - ty);
          w10[gi] = tx * (1 - ty);
          w01[gi] = (1 - tx) * ty;
          w11[gi] = tx * ty;
        }
      }
    }
  }
  return pc;
}

async function inflateZlibB64(b64) {
  const bin = Uint8Array.from(atob(b64), (ch) => ch.charCodeAt(0));
  const ds = new DecompressionStream('deflate');
  const writer = ds.writable.getWriter();
  writer.write(bin);
  writer.close();
  const buf = await new Response(ds.readable).arrayBuffer();
  return new Uint8Array(buf);
}

function paintFf1Canvas(cv, depth2cm, cols, rows, scale = 1.0) {
  const ctx = cv.getContext('2d');
  const img = ctx.createImageData(cols, rows);
  const out = img.data;
  const clean = new Float32Array(cols * rows);
  for (let r = 0; r < rows; r++) {
    for (let c = 0; c < cols; c++) {
      const i = r * cols + c;
      const dM = depth2cm[i] * 0.02 * scale;
      if (dM < 0.15) continue;
      let nb = 0;
      for (let dr = -1; dr <= 1; dr++) {
        const nr = r + dr;
        if (nr < 0 || nr >= rows) continue;
        for (let dc = -1; dc <= 1; dc++) {
          if (dr === 0 && dc === 0) continue;
          const nc = c + dc;
          if (nc < 0 || nc >= cols) continue;
          if (depth2cm[nr * cols + nc] * 0.02 * scale >= 0.14) nb++;
        }
      }
      if (nb >= 2 || dM >= 0.45) clean[i] = dM;
    }
  }
  for (let r = 0; r < rows; r++) {
    for (let c = 0; c < cols; c++) {
      const i = r * cols + c;
      let v = clean[i];
      if (v < 0.15) {
        let s = 0, cnt = 0;
        for (let dr = -1; dr <= 1; dr++) {
          const nr = r + dr;
          if (nr < 0 || nr >= rows) continue;
          for (let dc = -1; dc <= 1; dc++) {
            const nc = c + dc;
            if (nc < 0 || nc >= cols) continue;
            const nv = clean[nr * cols + nc];
            if (nv >= 0.15) { s += nv; cnt++; }
          }
        }
        if (cnt >= 4) v = (s / cnt) * 0.72;
      }
      if (v < (state.displayPrefs.depthCutoffM || 0.15)) continue;
      const pi = i * 4;
      const [cr, cg, cb, ca] = colorForDepth(v);
      out[pi] = cr;
      out[pi + 1] = cg;
      out[pi + 2] = cb;
      out[pi + 3] = Math.round(ca * 0.92);
    }
  }
  ctx.putImageData(img, 0, 0);
}

let _ff1LazyRedrawTimer = null;
function scheduleFf1LazyRedraw() {
  if (_ff1LazyRedrawTimer) return;
  _ff1LazyRedrawTimer = setTimeout(() => {
    _ff1LazyRedrawTimer = null;
    if (overlayState.showFlashFlood) renderFlashFloodOverlay(true);
    if (typeof updateLiveMetrics === 'function') updateLiveMetrics();
    if (typeof refreshAlertsAndBeacons === 'function') refreshAlertsAndBeacons();
    if (state.verdictTarget && typeof renderSiteVerdict === 'function') renderSiteVerdict(true);
  }, 60);
}

function getActiveFf1Frame(p, targetMs) {
  if (state.envelopeMode && p.depth2cm) {
    return { key: 'env:1', depth2cm: p.depth2cm, scale: 1.0 };
  }
  // Smooth physical recession tail after simulated endMs (tau = 12 h) so floodwater never drops off a cliff
  const extraHr = targetMs > p.endMs ? (targetMs - p.endMs) / 3600_000 : 0;
  const scale = extraHr > 0 ? Math.exp(-extraHr / 12.0) : 1.0;
  const scaleKey = Math.round(scale * 20);
  if (Array.isArray(p.frames) && p.frames.length) {
    let bestIdx = 0;
    let bestDt = Math.abs(p.frames[0].timeMs - targetMs);
    for (let i = 1; i < p.frames.length; i++) {
      const dt = Math.abs(p.frames[i].timeMs - targetMs);
      if (dt < bestDt) {
        bestDt = dt;
        bestIdx = i;
      }
    }
    const fr = p.frames[bestIdx];
    if (fr.depth2cm) {
      fr.lastUsed = Date.now();
      return { key: `${bestIdx}:${scaleKey}`, depth2cm: fr.depth2cm, scale };
    }
    if (fr.b64 && !fr.loading) {
      fr.loading = true;
      inflateZlibB64(fr.b64).then((fd) => {
        if (fd && fd.length === p.cols * p.rows) {
          fr.depth2cm = fd;
          fr.lastUsed = Date.now();
          // LRU eviction: keep up to 5 inflated frames per patch (covers prev/now/next trend + scrub without thrashing)
          const inflated = p.frames.filter((x) => x.depth2cm);
          if (inflated.length > 5) {
            inflated.sort((a, b) => (a.lastUsed || 0) - (b.lastUsed || 0));
            for (let k = 0; k < inflated.length - 5; k++) {
              if (inflated[k] !== fr && inflated[k].b64) inflated[k].depth2cm = null;
            }
          }
          scheduleFf1LazyRedraw();
        }
      }).catch(() => {}).finally(() => { fr.loading = false; });
    }
    // Fallback to nearest already-inflated frame while target frame inflates (~2 ms)
    let fbIdx = -1;
    let fbDt = Infinity;
    for (let i = 0; i < p.frames.length; i++) {
      if (!p.frames[i].depth2cm) continue;
      const dt = Math.abs(p.frames[i].timeMs - targetMs);
      if (dt < fbDt) { fbDt = dt; fbIdx = i; }
    }
    if (fbIdx >= 0) {
      return { key: `${fbIdx}:${scaleKey}`, depth2cm: p.frames[fbIdx].depth2cm, scale };
    }
  }
  return { key: `-1:${scaleKey}`, depth2cm: p.depth2cm, scale };
}

async function ensureFf1Data() {
  if (overlayState.ff1Patches !== null || overlayState.ff1Loading) return overlayState.ff1Patches;
  overlayState.ff1Loading = true;
  try {
    const resp = await fetch(apiUrl('api/v1/live/ff1'));
    if (resp.ok) {
      const data = await resp.json();
      const rawPatches = Array.isArray(data?.patches) ? data.patches : [];
      const nowMs = typeof getCurrentFrameEpochMs === 'function' ? getCurrentFrameEpochMs() : Date.now();
      const items = await Promise.all(rawPatches.map(async (p, idx) => {
        if (!p.depth_2cm_zlib_b64 || !Array.isArray(p.bounds) || p.bounds.length !== 4) return null;
        try {
          const cols = Number(p.cols) || 0;
          const rows = Number(p.rows) || 0;
          if (cols <= 0 || rows <= 0) return null;
          const depth2cm = await inflateZlibB64(p.depth_2cm_zlib_b64);
          if (depth2cm.length !== cols * rows) return null;
          const frames = [];
          if (Array.isArray(p.frames) && p.frames.length) {
            for (const fr of p.frames) {
              if (!fr.depth_2cm_zlib_b64 || !fr.time_utc) continue;
              const fMs = Date.parse(fr.time_utc);
              if (!Number.isFinite(fMs)) continue;
              frames.push({ timeMs: fMs, peakDepthM: Number(fr.peak_depth_m) || 0, b64: fr.depth_2cm_zlib_b64, depth2cm: null, loading: false });
            }
            frames.sort((a, b) => a.timeMs - b.timeMs);
            if (frames.length) {
              let nowIdx = 0;
              let bestDt = Math.abs(frames[0].timeMs - nowMs);
              for (let i = 1; i < frames.length; i++) {
                const dt = Math.abs(frames[i].timeMs - nowMs);
                if (dt < bestDt) { bestDt = dt; nowIdx = i; }
              }
              const fd = await inflateZlibB64(frames[nowIdx].b64);
              if (fd.length === cols * rows) {
                frames[nowIdx].depth2cm = fd;
                frames[nowIdx].b64 = null;
              }
            }
          }
          const cv = document.createElement('canvas');
          cv.width = cols;
          cv.height = rows;
          return {
            id: `ff1-p-${idx}`,
            name: String(p.name || ''),
            bounds: p.bounds,
            cols,
            rows,
            startMs: Date.parse(p.storm_start_utc || '') || 0,
            peakMs: Date.parse(p.storm_peak_utc || '') || 0,
            endMs: Date.parse(p.storm_end_utc || '') || 0,
            peakDepthM: Number(p.peak_depth_m || 0),
            areaKm2: Number(p.flooded_area_km2 || 0),
            peakRain5m: Number(p.peak_rain_5m_mm_hr || 0),
            totalRainMm: Number(p.total_rain_mm || 0),
            s1Sat: Number.isFinite(Number(p.s1_saturation)) ? Number(p.s1_saturation) : null,
            s1ApiMm: Number.isFinite(Number(p.s1_api_mm)) ? Number(p.s1_api_mm) : null,
            depth2cm,
            frames,
            paintedFrameIdx: -1,
            canvas: cv,
          };
        } catch (_) {
          return null;
        }
      }));
      overlayState.ff1Patches = items.filter(Boolean);
    }
  } catch (_) {}
  overlayState.ff1Loading = false;
  if (overlayState.ff1Patches && overlayState.ff1Patches.length) {
    if (overlayState.showFlashFlood) renderFlashFloodOverlay(true);
    if (typeof updateLiveMetrics === 'function') updateLiveMetrics();
    if (typeof refreshAlertsAndBeacons === 'function') refreshAlertsAndBeacons();
  }
  return overlayState.ff1Patches;
}

function sampleFf1DepthAt(lon, lat, targetMs) {
  const patches = overlayState.ff1Patches;
  if (state.profile === 'researcher' || !Array.isArray(patches) || !patches.length) return null;
  let best = null;
  for (const p of patches) {
    if (!state.envelopeMode && (targetMs < p.startMs - 1800_000 || targetMs > p.endMs + 36 * 3600_000)) continue;
    const [minLon, minLat, maxLon, maxLat] = p.bounds;
    if (lon < minLon || lon > maxLon || lat < minLat || lat > maxLat) continue;
    const col = Math.floor(((lon - minLon) / Math.max(1e-9, maxLon - minLon)) * p.cols);
    const row = Math.floor(((maxLat - lat) / Math.max(1e-9, maxLat - minLat)) * p.rows);
    if (col < 0 || col >= p.cols || row < 0 || row >= p.rows) continue;
    const activeFr = getActiveFf1Frame(p, targetMs);
    const cellIdx = row * p.cols + col;
    const dM = activeFr.depth2cm[cellIdx] * 0.02 * activeFr.scale;
    const cellPeakM = p.depth2cm ? p.depth2cm[cellIdx] * 0.02 : dM;
    if ((dM >= 0.08 || cellPeakM >= 0.08) && (!best || Math.max(dM, cellPeakM) > Math.max(best.depthM, best.cellPeakM || 0))) {
      best = {
        depthM: dM,
        cellPeakM,
        name: p.name,
        areaKm2: p.areaKm2,
        peakRain5m: p.peakRain5m,
        totalRainMm: p.totalRainMm,
        s1Sat: p.s1Sat,
        s1ApiMm: p.s1ApiMm,
      };
    }
  }
  return best;
}

function syncFf1MapLayers(targetMs) {
  if (!map || !map.isStyleLoaded()) return;
  const patches = overlayState.ff1Patches;
  // Physical 30m FF1 water belongs to the unified floodwater layer across Obs -> NOW -> Forecast
  const show = Boolean(
    state.profile !== 'researcher' &&
    state.displayPrefs.showFlood !== false &&
    Array.isArray(patches) &&
    patches.length
  );
  if (!Array.isArray(patches)) return;
  const beforeId = (map.getLayer('arus-river-halo') ? 'arus-river-halo' : undefined)
    || (typeof findFloodInsertBeforeId === 'function' ? findFloodInsertBeforeId() : undefined)
    || (typeof findFirstLabelLayerId === 'function' ? findFirstLabelLayerId() : undefined);
  const floodOp = Number.isFinite(Number(state.displayPrefs?.floodOpacity))
    ? Math.max(0.1, Math.min(1.0, Number(state.displayPrefs.floodOpacity)))
    : 0.88;

  for (const p of patches) {
    const inWin = state.envelopeMode || (targetMs >= p.startMs - 1800_000 && targetMs <= p.endMs + 36 * 3600_000);
    const active = show && inWin;
    const srcId = p.id;
    const lyrId = `${p.id}-lyr`;
    const hasLyr = Boolean(map.getLayer(lyrId));
    if (active) {
      const fr = getActiveFf1Frame(p, targetMs);
      const frameChanged = fr.key !== p.paintedFrameKey;
      if (frameChanged) {
        paintFf1Canvas(p.canvas, fr.depth2cm, p.cols, p.rows, fr.scale);
        p.paintedFrameKey = fr.key;
      }
      if (!map.getSource(srcId)) {
        const [minLon, minLat, maxLon, maxLat] = p.bounds;
        try {
          map.addSource(srcId, {
            type: 'canvas',
            canvas: p.canvas,
            animate: false,
            coordinates: [
              [minLon, maxLat],
              [maxLon, maxLat],
              [maxLon, minLat],
              [minLon, minLat],
            ],
          });
          map.addLayer(
            {
              id: lyrId,
              type: 'raster',
              source: srcId,
              paint: {
                'raster-opacity': floodOp,
                'raster-resampling': 'linear',
                'raster-fade-duration': 0,
              },
            },
            beforeId
          );
        } catch (_) {}
      } else {
        if (frameChanged) {
          const src = map.getSource(srcId);
          if (src && typeof src.play === 'function' && typeof src.pause === 'function') {
            src.play();
            src.pause();
          }
          map.triggerRepaint();
        }
        if (hasLyr) {
          try { map.setLayoutProperty(lyrId, 'visibility', 'visible'); } catch (_) {}
        }
      }
    } else if (hasLyr) {
      try { map.setLayoutProperty(lyrId, 'visibility', 'none'); } catch (_) {}
    }
  }
}

async function ensureWaterLevelsData() {
  if (overlayState.waterLevels || overlayState.waterLevelsLoading) return overlayState.waterLevels;
  overlayState.waterLevelsLoading = true;
  try {
    const [resp, rsfResp] = await Promise.all([
      fetch(apiUrl('api/v1/live/waterlevels')),
      fetch(apiUrl('api/v1/live/river-stage-forecast')).catch(() => null),
    ]);
    if (resp.ok) {
      const data = await resp.json();
      if (data && Array.isArray(data.stations)) {
        overlayState.waterLevels = data;
      }
    }
    if (rsfResp && rsfResp.ok) {
      const rsfData = await rsfResp.json();
      if (rsfData && rsfData.stations) {
        overlayState.riverStageForecast = rsfData;
      }
    }
  } catch (_) {}
  overlayState.waterLevelsLoading = false;
  if (overlayState.waterLevels && state.verdictTarget && typeof renderSiteVerdict === 'function') {
    renderSiteVerdict(true);
  }
  return overlayState.waterLevels;
}

async function ensureServerAlertsData(forceRefresh = false) {
  if (overlayState.serverAlertsUnsupported || overlayState.serverAlertsLoading) return overlayState.serverAlerts;
  const ageMs = Date.now() - (overlayState.serverAlertsFetchedMs || 0);
  if (!forceRefresh && overlayState.serverAlerts && ageMs < 300_000) return overlayState.serverAlerts;
  overlayState.serverAlertsLoading = true;
  try {
    const resp = await fetch(apiUrl('api/v1/live/alerts'));
    if (resp.status === 404) {
      overlayState.serverAlertsUnsupported = true;
    } else if (resp.ok) {
      const data = await resp.json();
      if (data && Array.isArray(data.frames)) {
        const prevCycle = overlayState.serverAlerts?.cycle_id || '';
        overlayState.serverAlerts = data;
        overlayState.serverAlertsFetchedMs = Date.now();
        if (overlayState.showFlashFlood && data.cycle_id !== prevCycle) {
          wxAnim.ffrDataKey = '';
          renderFlashFloodOverlay(true);
        }
      }
    }
  } catch (_) {}
  overlayState.serverAlertsLoading = false;
  return overlayState.serverAlerts;
}

function pickServerAlertsFrame(targetMs) {
  const srv = overlayState.serverAlerts;
  if (!srv || !Array.isArray(srv.frames) || !srv.frames.length) return null;
  let bestRadar = null, bestRadarDt = Infinity;
  let bestObs = null, bestObsDt = Infinity;
  let bestGlobal = null, bestGlobalDt = Infinity;
  for (const fr of srv.frames) {
    const dt = Math.abs((fr.valid_ms || 0) - targetMs);
    if (fr.source === 'radar-5km' && dt < bestRadarDt) { bestRadarDt = dt; bestRadar = fr; }
    else if (fr.source === 'obs' && dt < bestObsDt) { bestObsDt = dt; bestObs = fr; }
    else if (fr.source === 'global-nwp' && dt < bestGlobalDt) { bestGlobalDt = dt; bestGlobal = fr; }
  }
  let chosen = null;
  if (bestRadar && bestRadarDt <= 35 * 60_000) chosen = bestRadar;
  else if (bestObs && bestObsDt <= 45 * 60_000) chosen = bestObs;
  else if (bestGlobal && bestGlobalDt <= 90 * 60_000) chosen = bestGlobal;
  if (!chosen) return null;
  return {
    cycleId: srv.cycle_id || '',
    source: chosen.source,
    validMs: chosen.valid_ms,
    alerts: (chosen.alerts || []).map((a) => ({
      lat: Number(a.lat),
      lon: Number(a.lon),
      radiusKm: Number(a.radius_km || 14),
      peakMmHr: Number(a.peak_mm_hr || 0),
      peakP3h: Number(a.peak_3h_mm || 0),
      peak6h: Number(a.peak_6h_mm || 0),
      peak12h: Number(a.peak_12h_mm || 0),
      peak24h: Number(a.peak_24h_mm || 0),
      peakFfi: Number(a.peak_ffi || 0),
      trigger: a.trigger || '1h',
      triggerLabel: a.trigger_label || '',
      triggerMm: Number(a.trigger_mm || a.peak_mm_hr || 0),
      soilWet: Boolean(a.soil_wet),
      incomingMin: Number(a.incoming_min || 0),
      tier: a.tier === 'warning' ? 'warning' : 'watch',
      ibfTier: typeof a.ibf_tier === 'string' ? a.ibf_tier : null,
      severity: typeof a.severity === 'string' ? a.severity : null,
      ibiScore: Number.isFinite(Number(a.ibi_score)) ? Number(a.ibi_score) : null,
      runoffQMm: Number.isFinite(Number(a.runoff_q_mm)) ? Number(a.runoff_q_mm) : null,
      api72hMm: Number.isFinite(Number(a.api_72h_mm)) ? Number(a.api_72h_mm) : null,
      hydroEscalated: Boolean(a.hydro_escalated),
      source: a.source || chosen.source,
      label: a.label || '',
      code: a.code || '',
      alertId: a.alert_id || '',
      cycleId: srv.cycle_id || '',
    })),
  };
}

async function ensureRainObsData() {
  ensureWaterLevelsData();
  if (overlayState.rainObsData || overlayState.rainObsLoading) return overlayState.rainObsData;
  overlayState.rainObsLoading = true;
  try {
    const resp = await fetch(apiUrl('api/v1/live/rain-obs'));
    if (resp.ok) {
      const data = await resp.json();
      if (data && Array.isArray(data.points)) {
        overlayState.rainObsData = data;
      }
    }
  } catch (_) {}
  overlayState.rainObsLoading = false;
  if (overlayState.rainObsData && overlayState.showFlashFlood) {
    renderFlashFloodOverlay(true);
  }
  return overlayState.rainObsData;
}

function findActiveFlashFloodAlertAt(lon, lat) {
  const alerts = overlayState.ffrAlerts;
  if (!overlayState.showFlashFlood || !Array.isArray(alerts) || !alerts.length) return null;
  const cosLat = Math.max(0.2, Math.cos(lat * Math.PI / 180));
  let best = null;
  for (const a of alerts) {
    const dKm = Math.hypot((a.lat - lat) * 111.32, (a.lon - lon) * 111.32 * cosLat);
    if (dKm <= a.radiusKm) {
      if (!best || a.peakFfi > best.peakFfi) best = a;
    }
  }
  return best;
}

function sampleObservedRainAt(lon, lat, targetMs) {
  const pts = overlayState.rainObsData?.points;
  if (!Array.isArray(pts) || !pts.length) return null;
  if (targetMs > getClockNowMs() + 1800_000) return null;
  const kCur = fmtUtcHourKey(targetMs);
  const cosLat = Math.max(0.2, Math.cos(lat * Math.PI / 180));
  // Only snap direct gauge obs within 5 km, and include dry (0 mm) gauges so a distant wet gauge never paints dry towns
  let bestDist = 5.0;
  let bestVal = null;
  for (const p of pts) {
    const hu = p.hourly_utc;
    if (!hu) continue;
    const dKm = Math.hypot((Number(p.lat) - lat) * 111.32, (Number(p.lon) - lon) * 111.32 * cosLat);
    if (dKm < bestDist) {
      bestDist = dKm;
      bestVal = (kCur in hu) ? Number(hu[kCur]) : 0.0;
    }
  }
  return bestVal;
}

function fmtUtcHourKey(ms) {
  const d = new Date(Math.floor(ms / 3600_000) * 3600_000);
  const pad = (n) => String(n).padStart(2, '0');
  return `${d.getUTCFullYear()}-${pad(d.getUTCMonth() + 1)}-${pad(d.getUTCDate())}T${pad(d.getUTCHours())}:00:00Z`;
}

function detectObservedFlashFloodAlerts(targetMs) {
  const pts = overlayState.rainObsData?.points;
  if (!Array.isArray(pts) || !pts.length) return null;
  const kCur = fmtUtcHourKey(targetMs);
  const kPrev = fmtUtcHourKey(targetMs - 3600_000);
  const kPrev2 = fmtUtcHourKey(targetMs - 7200_000);

  let anyHourMatch = false;
  const hits = [];
  for (const p of pts) {
    const hu = p.hourly_utc;
    if (!hu || typeof hu !== 'object') continue;
    if (kCur in hu || kPrev in hu) anyHourMatch = true;
    const lat = Number(p.lat);
    const lon = Number(p.lon);
    if (!Number.isFinite(lat) || !Number.isFinite(lon)) continue;
    const p1h = Number(hu[kCur] || 0);
    const p3h = Number(hu[kPrev2] || 0) + Number(hu[kPrev] || 0) + p1h;
    if (p1h < 18.0 && p3h < 40.0) continue;
    const ev = evaluateFlashFloodTier(p1h, p3h, lon, lat, false);
    if (!ev) continue;
    hits.push({
      lat,
      lon,
      name: String(p.name || '').trim(),
      p1h,
      p3h,
      ffi: ev.ffi,
      tier: ev.tier,
    });
  }
  if (!anyHourMatch) return null;
  if (!hits.length) return [];

  // Cluster triggered gauges within 10 km into crisp city-scale alerts
  hits.sort((a, b) => b.ffi - a.ffi);
  const used = new Uint8Array(hits.length);
  const alerts = [];
  for (let i = 0; i < hits.length; i++) {
    if (used[i]) continue;
    used[i] = 1;
    const seed = hits[i];
    const cosLat = Math.max(0.2, Math.cos(seed.lat * Math.PI / 180));
    let maxDistKm = 0;
    let peakFfi = seed.ffi;
    let peakMmHr = seed.p1h;
    let peakP3h = seed.p3h;
    let tier = seed.tier;
    for (let j = i + 1; j < hits.length; j++) {
      if (used[j]) continue;
      const dKm = Math.hypot((hits[j].lat - seed.lat) * 111.32, (hits[j].lon - seed.lon) * 111.32 * cosLat);
      if (dKm <= 10.0) {
        used[j] = 1;
        if (dKm > maxDistKm) maxDistKm = dKm;
        if (hits[j].ffi > peakFfi) peakFfi = hits[j].ffi;
        if (hits[j].p1h > peakMmHr) peakMmHr = hits[j].p1h;
        if (hits[j].p3h > peakP3h) peakP3h = hits[j].p3h;
        if (hits[j].tier === 'warning') tier = 'warning';
      }
    }
    alerts.push({
      lat: seed.lat,
      lon: seed.lon,
      label: seed.name,
      source: 'obs',
      peakFfi,
      peakMmHr,
      peakP3h,
      radiusKm: Math.max(6.5, Math.min(14.0, maxDistKm + 5.5)),
      tier,
    });
  }
  return alerts.slice(0, 14);
}

function renderFlashFloodOverlay(force) {
  const cvs = ensureWeatherCanvases();
  if (!cvs || !map || !cvs.ffrCanvas) return;
  const fcv = cvs.ffrCanvas;
  const rect = map.getContainer().getBoundingClientRect();
  const w = Math.max(1, Math.round(rect.width));
  const h = Math.max(1, Math.round(rect.height));
  if (fcv.width !== w || fcv.height !== h) {
    fcv.width = w;
    fcv.height = h;
  }
  const fctx = fcv.getContext('2d');
  fcv.style.pointerEvents = 'none';
  const cntEl = $('ov-flash-flood-count');
  const targetMs = typeof getCurrentFrameEpochMs === 'function' ? getCurrentFrameEpochMs() : getClockNowMs();
  if (overlayState.ff1Patches === null && !overlayState.ff1Loading) {
    ensureFf1Data();
  }
  syncFf1MapLayers(targetMs);
  if (!overlayState.showFlashFlood || state.profile === 'researcher') {
    fctx.clearRect(0, 0, w, h);
    wxAnim.ffrLastKey = '';
    wxAnim.ffrDataKey = '';
    wxAnim.ffrDrawKey = '';
    wxAnim.ffrCachedAlerts = [];
    const hadAlerts = overlayState.ffrAlerts.length > 0;
    overlayState.ffrAlerts = [];
    clearFlashFloodMarkers();
    if (cntEl) cntEl.textContent = '';
    if (hadAlerts && typeof renderAlertsButtonAndDropdown === 'function') {
      renderAlertsButtonAndDropdown(cachedFloodClusters || []);
    }
    return;
  }
  if (!overlayState.rainObsData && !overlayState.rainObsLoading) {
    ensureRainObsData();
  }
  if (!overlayState.serverAlertsUnsupported) {
    ensureServerAlertsData();
  }

  const ctr = map.getCenter();
  const srvFrame = pickServerAlertsFrame(targetMs);
  if (srvFrame) {
    const dataKey = `srv:${srvFrame.cycleId}:${srvFrame.source}:${srvFrame.validMs}`;
    const drawKey = `${dataKey}|${ctr.lng.toFixed(4)}:${ctr.lat.toFixed(4)}:${map.getZoom().toFixed(3)}:${w}x${h}`;
    if (!force && wxAnim.ffrDrawKey === drawKey) return;
    const alerts = srvFrame.alerts;
    wxAnim.ffrDataKey = dataKey;
    wxAnim.ffrCachedAlerts = alerts;
    wxAnim.ffrLastKey = drawKey;
    wxAnim.ffrDrawKey = drawKey;
    const prevSig = overlayState.ffrAlerts.map((a) => `${a.code || ''}:${resolveFlashFloodIbf(a).ibfTier}:${a.lat.toFixed(2)},${a.lon.toFixed(2)}`).join('|');
    const nextSig = alerts.map((a) => `${a.code || ''}:${resolveFlashFloodIbf(a).ibfTier}:${a.lat.toFixed(2)},${a.lon.toFixed(2)}`).join('|');
    overlayState.ffrAlerts = alerts;
    if (cntEl) cntEl.textContent = alerts.length > 0 ? String(alerts.length) : '';
    fctx.clearRect(0, 0, w, h);
    for (const a of alerts) {
      const pt = map.project([a.lon, a.lat]);
      const cosLat = Math.max(0.2, Math.cos(a.lat * Math.PI / 180));
      const dLon = a.radiusKm / (111.32 * cosLat);
      const edgePt = map.project([a.lon + dLon, a.lat]);
      const radPx = Math.max(18, Math.hypot(edgePt.x - pt.x, edgePt.y - pt.y));
      const ibfTier = resolveFlashFloodIbf(a).ibfTier;
      const isRed = ibfTier === 'red';
      const isAmber = ibfTier === 'amber';
      fctx.save();
      fctx.beginPath();
      fctx.arc(pt.x, pt.y, radPx, 0, Math.PI * 2);
      fctx.fillStyle = isRed ? 'rgba(220, 38, 38, 0.13)' : (isAmber ? 'rgba(234, 88, 12, 0.12)' : 'rgba(250, 204, 21, 0.12)');
      fctx.fill();
      fctx.lineWidth = isRed ? 2.2 : (isAmber ? 2.0 : 1.6);
      fctx.strokeStyle = isRed ? 'rgba(220, 38, 38, 0.88)' : (isAmber ? 'rgba(234, 88, 12, 0.86)' : 'rgba(161, 98, 7, 0.82)');
      fctx.setLineDash(isRed ? [7, 5] : (isAmber ? [6, 5] : [4, 5]));
      fctx.stroke();
      if (isRed && radPx >= 28) {
        fctx.beginPath();
        fctx.arc(pt.x, pt.y, radPx * 0.52, 0, Math.PI * 2);
        fctx.setLineDash([]);
        fctx.lineWidth = 1.1;
        fctx.strokeStyle = 'rgba(220, 38, 38, 0.34)';
        fctx.stroke();
      }
      fctx.restore();
    }
    renderFlashFloodMarkers(alerts);
    if (prevSig !== nextSig && typeof renderAlertsButtonAndDropdown === 'function') {
      renderAlertsButtonAndDropdown(cachedFloodClusters || []);
    }
    return;
  }

  const isObsWindow = targetMs <= getClockNowMs() + 1800_000;
  const rainPts = overlayState.rainObsData?.points;
  const shelterPts = overlayState.shelterData?.points;
  const monCount = (Array.isArray(rainPts) ? rainPts.length : 0) + (Array.isArray(shelterPts) ? shelterPts.length : 0);
  const bndCount = Array.isArray(state.catalogBoundaries) ? state.catalogBoundaries.length : 0;
  const demCount = state.liveOverlays ? state.liveOverlays.size : 0;

  let dataKey = '';
  let useObs = false;
  let globalCtx = null;

  if (isObsWindow && overlayState.rainObsData) {
    const obsHourKey = fmtUtcHourKey(targetMs);
    dataKey = `obs:${obsHourKey}:m${monCount}:b${bndCount}:d${demCount}`;
    useObs = true;
  } else {
    const regMeta = wxAnim.regMeta;
    const regBr = regMeta ? pickRegionalStepBracket(regMeta) : null;
    const regReady = Boolean(
      regBr && regBr.tw >= 0.25 &&
      (wxAnim.regStepCache?.has(regBr.s0) || wxAnim.regStepCache?.has(regBr.s1))
    );
    if (regBr && regBr.tw >= 0.25) {
      if (!wxAnim.regStepCache?.has(regBr.s0)) ensureRegionalWeatherStep(regBr.s0);
      if (regBr.s1 !== regBr.s0 && !wxAnim.regStepCache?.has(regBr.s1)) ensureRegionalWeatherStep(regBr.s1);
    }
    if (regReady) {
      const regAlpha = (wxAnim.regStepCache?.has(regBr.s0) && wxAnim.regStepCache?.has(regBr.s1) && regBr.s1 !== regBr.s0)
        ? regBr.alpha.toFixed(2)
        : (wxAnim.regStepCache?.has(regBr.s0) ? '0' : '1');
      dataKey = `reg:${regMeta.issued_utc || ''}:${regBr.s0}-${regBr.s1}:${regAlpha}:m${monCount}:b${bndCount}:d${demCount}`;
    } else {
      if (!wxAnim.meta) {
        ensureGlobalWeatherMeta();
        return;
      }
      const { s0, s1, alpha } = pickGlobalStepBracket(wxAnim.meta);
      const { sPrev, sNext, isHourly3h } = getFfiNeighborSteps(wxAnim.meta, s0);
      const tex0 = wxAnim.stepCache.get(s0);
      const tex1 = s1 !== s0 ? wxAnim.stepCache.get(s1) : tex0;
      const texPrev = isHourly3h ? wxAnim.stepCache.get(sPrev) : null;
      const texNext = isHourly3h ? wxAnim.stepCache.get(sNext) : null;
      if (!tex0) ensureGlobalWeatherStep(s0);
      if (s1 !== s0 && !tex1) ensureGlobalWeatherStep(s1);
      if (isHourly3h && !texPrev) ensureGlobalWeatherStep(sPrev);
      if (isHourly3h && !texNext) ensureGlobalWeatherStep(sNext);
      const tex = tex0 || tex1;
      if (!tex) return;
      const has3h = Boolean(
        texPrev && texNext &&
        texPrev.width === tex.width && texPrev.height === tex.height &&
        texNext.width === tex.width && texNext.height === tex.height
      );
      const blendBoth = Boolean(
        tex0 && tex1 && tex0 !== tex1 && alpha > 0.001 &&
        tex0.width === tex1.width && tex0.height === tex1.height
      );
      dataKey = `glb:${s0}-${s1}:${blendBoth ? alpha.toFixed(2) : (tex0 ? '0' : '1')}:${has3h ? '3h' : '1h'}:m${monCount}:b${bndCount}:d${demCount}`;
      globalCtx = { tex, tex1: blendBoth ? tex1 : null, texPrev: has3h ? texPrev : null, texNext: has3h ? texNext : null, alpha, tpMax: Number(wxAnim.meta.tp3h_max_mm || 60) };
    }
  }

  const drawKey = `${dataKey}|${ctr.lng.toFixed(4)}:${ctr.lat.toFixed(4)}:${map.getZoom().toFixed(3)}:${w}x${h}`;
  if (!force && wxAnim.ffrDrawKey === drawKey) return;

  let alerts = wxAnim.ffrCachedAlerts;
  if (wxAnim.ffrDataKey !== dataKey) {
    let detected = null;
    if (useObs) {
      detected = detectObservedFlashFloodAlerts(targetMs);
    }
    if (detected === null) {
      if (globalCtx) {
        detected = detectFlashFloodAlerts(globalCtx.tex, globalCtx.tex1, globalCtx.texPrev, globalCtx.texNext, globalCtx.alpha, globalCtx.tpMax);
      } else {
        detected = detectRegionalRadarAlerts() || [];
      }
    }
    alerts = detected;
    if (state.catalogBoundaries.length) {
      alerts = alerts.filter((a) => Boolean(findEnclosingCatalogBoundary(a.lon, a.lat)));
    }
    // Suppress flash-flood warnings in uninhabited deep-interior jungle (> 30 km from any observed rain gauge or shelter)
    const monRefs = [];
    if (Array.isArray(rainPts)) {
      for (const pt of rainPts) if (Number.isFinite(pt.lat) && Number.isFinite(pt.lon)) monRefs.push([pt.lat, pt.lon]);
    }
    if (Array.isArray(shelterPts)) {
      for (const s of shelterPts) {
        const sla = Number(s.latti ?? s.lat);
        const slo = Number(s.longi ?? s.lon);
        if (Number.isFinite(sla) && Number.isFinite(slo)) monRefs.push([sla, slo]);
      }
    }
    if (alerts.length > 0) {
      if (monRefs.length === 0) {
        alerts = [];
      } else {
        alerts = alerts.filter((a) => {
          const cosL = Math.max(0.2, Math.cos((a.lat * Math.PI) / 180));
          for (let i = 0; i < monRefs.length; i++) {
            const dKm = Math.hypot((a.lat - monRefs[i][0]) * 111.32, (a.lon - monRefs[i][1]) * 111.32 * cosL);
            if (dKm <= 30.0) return true;
          }
          return false;
        });
      }
    }
    wxAnim.ffrDataKey = dataKey;
    wxAnim.ffrCachedAlerts = alerts;
  }

  wxAnim.ffrLastKey = drawKey;
  wxAnim.ffrDrawKey = drawKey;
  const prevSig = overlayState.ffrAlerts.map((a) => `${resolveFlashFloodIbf(a).ibfTier}:${a.lat.toFixed(2)},${a.lon.toFixed(2)}`).join('|');
  const nextSig = alerts.map((a) => `${resolveFlashFloodIbf(a).ibfTier}:${a.lat.toFixed(2)},${a.lon.toFixed(2)}`).join('|');
  overlayState.ffrAlerts = alerts;
  if (cntEl) cntEl.textContent = alerts.length > 0 ? String(alerts.length) : '';

  fctx.clearRect(0, 0, w, h);
  for (const a of alerts) {
    const pt = map.project([a.lon, a.lat]);
    const cosLat = Math.max(0.2, Math.cos(a.lat * Math.PI / 180));
    const dLon = a.radiusKm / (111.32 * cosLat);
    const edgePt = map.project([a.lon + dLon, a.lat]);
    const radPx = Math.max(18, Math.hypot(edgePt.x - pt.x, edgePt.y - pt.y));
    const ibfTier = resolveFlashFloodIbf(a).ibfTier;
    const isRed = ibfTier === 'red';
    const isAmber = ibfTier === 'amber';

    fctx.save();
    fctx.beginPath();
    fctx.arc(pt.x, pt.y, radPx, 0, Math.PI * 2);
    fctx.fillStyle = isRed ? 'rgba(220, 38, 38, 0.13)' : (isAmber ? 'rgba(234, 88, 12, 0.12)' : 'rgba(250, 204, 21, 0.12)');
    fctx.fill();
    fctx.lineWidth = isRed ? 2.2 : (isAmber ? 2.0 : 1.6);
    fctx.strokeStyle = isRed ? 'rgba(220, 38, 38, 0.88)' : (isAmber ? 'rgba(234, 88, 12, 0.86)' : 'rgba(161, 98, 7, 0.82)');
    fctx.setLineDash(isRed ? [7, 5] : (isAmber ? [6, 5] : [4, 5]));
    fctx.stroke();

    if (isRed && radPx >= 28) {
      fctx.beginPath();
      fctx.arc(pt.x, pt.y, radPx * 0.52, 0, Math.PI * 2);
      fctx.setLineDash([]);
      fctx.lineWidth = 1.1;
      fctx.strokeStyle = 'rgba(220, 38, 38, 0.34)';
      fctx.stroke();
    }
    fctx.restore();
  }

  renderFlashFloodMarkers(alerts);
  if (prevSig !== nextSig && typeof renderAlertsButtonAndDropdown === 'function') {
    renderAlertsButtonAndDropdown(cachedFloodClusters || []);
  }
}

function _synopticCategory(windKmh, mslpHpa) {
  const w = Number(windKmh || 0);
  const p = Number(mslpHpa || 1012);
  if (w >= 178 || p <= 965) return { code: 'IC', label: 'Intense Tropical Cyclone', color: '#dc2626', text: '#ffffff', key: 'red', isSwirl: true };
  if (w >= 119 || p <= 985) return { code: 'TC', label: 'Tropical Cyclone', color: '#f97316', text: '#ffffff', key: 'orange', isSwirl: true };
  if (w >= 89 || p <= 996) return { code: 'TS', label: 'Severe Tropical Storm', color: '#eab308', text: '#0f172a', key: 'yellow', isSwirl: true };
  if (w >= 55 || p <= 1003) return { code: 'C1', label: 'Tropical Depression', color: '#16a34a', text: '#ffffff', key: 'green', isSwirl: w >= 63 };
  return { code: 'L', label: 'Tropical Disturbance', color: '#7c3aed', text: '#ffffff', key: 'purple', isSwirl: false };
}

function _unwrapTrackFixes(fixes) {
  if (!fixes || !fixes.length) return [];
  const out = [{ ...fixes[0], ulon: fixes[0].lon }];
  for (let i = 1; i < fixes.length; i++) {
    let lon = fixes[i].lon;
    const prev = out[i - 1].ulon;
    while (lon - prev > 180) lon -= 360;
    while (lon - prev < -180) lon += 360;
    out.push({ ...fixes[i], ulon: lon });
  }
  return out;
}

function _interpSynopticFix(track, targetHr) {
  const fx = track.fixes || [];
  if (!fx.length) return null;
  if (targetHr < fx[0].step_h - 3 || targetHr > fx[fx.length - 1].step_h + 3) return null;
  if (targetHr <= fx[0].step_h) return fx[0];
  if (targetHr >= fx[fx.length - 1].step_h) return fx[fx.length - 1];
  for (let i = 0; i < fx.length - 1; i++) {
    const a = fx[i];
    const b = fx[i + 1];
    if (targetHr >= a.step_h && targetHr <= b.step_h) {
      const span = Math.max(1e-6, b.step_h - a.step_h);
      const t = (targetHr - a.step_h) / span;
      let dlon = b.lon - a.lon;
      if (dlon > 180) dlon -= 360;
      if (dlon < -180) dlon += 360;
      let lon = a.lon + dlon * t;
      if (lon > 180) lon -= 360;
      if (lon < -180) lon += 360;
      return {
        step_h: targetHr,
        lat: a.lat + (b.lat - a.lat) * t,
        lon,
        min_mslp_hpa: a.min_mslp_hpa + (b.min_mslp_hpa - a.min_mslp_hpa) * t,
        max_wind_kmh: (a.max_wind_kmh || 0) + ((b.max_wind_kmh || 0) - (a.max_wind_kmh || 0)) * t,
        cyclonic_vort_850: a.cyclonic_vort_850 + (b.cyclonic_vort_850 - a.cyclonic_vort_850) * t,
        peak_ivt_kg_m_s: a.peak_ivt_kg_m_s + (b.peak_ivt_kg_m_s - a.peak_ivt_kg_m_s) * t,
        hemisphere: a.hemisphere,
      };
    }
  }
  return fx[0];
}

function _synopticMotionAndTrend(track, targetHr) {
  const fx = (track && track.fixes) || [];
  if (fx.length < 2) return { motionText: 'Nearly stationary', trendText: 'Steady' };
  let idx = 0;
  for (let i = 0; i < fx.length - 1; i++) {
    if (targetHr >= fx[i].step_h && targetHr <= fx[i + 1].step_h) { idx = i; break; }
    if (targetHr > fx[i + 1].step_h) idx = i;
  }
  const a = fx[idx];
  const b = fx[Math.min(fx.length - 1, idx + 1)];
  const dtH = Math.max(1, b.step_h - a.step_h);
  let dlon = b.lon - a.lon;
  if (dlon > 180) dlon -= 360;
  if (dlon < -180) dlon += 360;
  const dyKm = (b.lat - a.lat) * 111.32;
  const dxKm = dlon * Math.cos(((a.lat + b.lat) * 0.5) * Math.PI / 180) * 111.32;
  const spdKmh = Math.round(Math.hypot(dxKm, dyKm) / dtH);
  const dirs = ['N', 'NE', 'E', 'SE', 'S', 'SW', 'W', 'NW'];
  const brg = (Math.atan2(dxKm, dyKm) * 180 / Math.PI + 360) % 360;
  const motionText = spdKmh < 4 ? 'Nearly stationary' : `Moving ${dirs[Math.round(brg / 45) % 8]} at ${spdKmh} km/h`;
  const fLater = fx.find((x) => x.step_h >= a.step_h + 18) || fx[fx.length - 1];
  const dp = fLater.min_mslp_hpa - a.min_mslp_hpa;
  const trendText = dp <= -3.0 ? 'Intensifying' : (dp >= 3.0 ? 'Weakening' : 'Steady');
  return { motionText, trendText };
}

function _buildForecastConePolygon(unwrappedFixes, targetHr) {
  const future = unwrappedFixes.filter((f) => f.step_h >= Math.max(0, targetHr - 3));
  if (future.length < 2) return null;
  // Standard expanding forecast uncertainty radius (km): 45 km at +0h -> ~440 km at +144h
  const radKmAt = (dh) => 45 + Math.min(420, Math.max(0, dh) * 2.9);
  const left = [];
  const right = [];
  const startH = future[0].step_h;
  for (let i = 0; i < future.length; i++) {
    const f = future[i];
    const prev = future[Math.max(0, i - 1)];
    const next = future[Math.min(future.length - 1, i + 1)];
    const cosL = Math.max(0.25, Math.cos(f.lat * Math.PI / 180));
    const tx = (next.ulon - prev.ulon) * cosL;
    const ty = next.lat - prev.lat;
    const len = Math.hypot(tx, ty) || 1;
    const nx = -ty / len;
    const ny = tx / len;
    const rDeg = radKmAt(f.step_h - startH) / 111.32;
    left.push([f.ulon + (nx * rDeg) / cosL, f.lat + ny * rDeg]);
    right.push([f.ulon - (nx * rDeg) / cosL, f.lat - ny * rDeg]);
  }
  // Smooth rounded endcap around final forecast point
  const last = future[future.length - 1];
  const prevL = future[future.length - 2];
  const cosEnd = Math.max(0.25, Math.cos(last.lat * Math.PI / 180));
  const ang0 = Math.atan2(last.lat - prevL.lat, (last.ulon - prevL.ulon) * cosEnd);
  const rEnd = radKmAt(last.step_h - startH) / 111.32;
  const cap = [];
  for (let k = 1; k <= 9; k++) {
    const a = ang0 + Math.PI / 2 - (k * Math.PI) / 10;
    cap.push([last.ulon + (Math.cos(a) * rEnd) / cosEnd, last.lat + Math.sin(a) * rEnd]);
  }
  const ring = [...left, ...cap, ...right.reverse(), left[0]];
  return { type: 'Feature', geometry: { type: 'Polygon', coordinates: [ring] }, properties: {} };
}

function _synopticMarkerSvg(cat, clockwise) {
  if (!cat.isSwirl) {
    return `<svg class="syn-marker-icon" width="22" height="22" viewBox="0 0 22 22" aria-hidden="true">
      <circle cx="11" cy="11" r="7.5" fill="${cat.color}" stroke="#ffffff" stroke-width="2.6"/>
    </svg>`;
  }
  // Standard crisp 2-arm WMO/NHC hurricane symbol (solid, high contrast, mirrored for SH clockwise)
  const tx = clockwise ? 'transform="translate(32 0) scale(-1 1)"' : '';
  return `<svg class="syn-marker-icon" width="32" height="32" viewBox="0 0 32 32" aria-hidden="true">
    <g ${tx}>
      <path d="M16 9.5 C12.5 9.5 9.8 12.2 9.5 15.6 C9.2 19.6 11.4 24.0 16.8 27.6 C15.2 24.4 15.8 22.4 17.6 21.8 C20.4 20.9 22.5 18.7 22.5 16.0 C22.5 12.4 19.6 9.5 16 9.5 Z M16 22.5 C19.5 22.5 22.2 19.8 22.5 16.4 C22.8 12.4 20.6 8.0 15.2 4.4 C16.8 7.6 16.2 9.6 14.4 10.2 C11.6 11.1 9.5 13.3 9.5 16.0 C9.5 19.6 12.4 22.5 16 22.5 Z"
        fill="${cat.color}" stroke="#ffffff" stroke-width="2.4" stroke-linejoin="round"/>
      <circle cx="16" cy="16" r="5.6" fill="${cat.color}" stroke="#ffffff" stroke-width="1.6"/>
      <circle cx="16" cy="16" r="2.6" fill="#ffffff"/>
    </g>
  </svg>`;
}

function _clearSynopticMarkers() {
  for (const m of (overlayState.synopticMarkers || [])) {
    try { m.remove(); } catch {}
  }
  overlayState.synopticMarkers = [];
}

function _synopticDisplayTitle(track, cat) {
  const nm = track && track.name ? String(track.name).trim() : '';
  if (!nm) return cat.label;
  if (/^invest\b/i.test(nm)) return nm;
  return `${cat.label} ${nm}`;
}

function _fmtFixDateTime(runMs, stepH) {
  const dt = Number.isFinite(runMs) ? new Date(runMs + stepH * 3600000) : new Date(Date.now() + stepH * 3600000);
  const months = ['Jan', 'Feb', 'Mar', 'Apr', 'May', 'Jun', 'Jul', 'Aug', 'Sep', 'Oct', 'Nov', 'Dec'];
  const days = ['Sun', 'Mon', 'Tue', 'Wed', 'Thu', 'Fri', 'Sat'];
  const hr24 = dt.getHours();
  const ap = hr24 >= 12 ? 'PM' : 'AM';
  const hr12 = hr24 % 12 || 12;
  return {
    dateStr: `${dt.getDate()} ${months[dt.getMonth()]}`,
    dayStr: days[dt.getDay()],
    timeStr: `${hr12} ${ap}`,
  };
}

function _showSynopticFixCallout(coords, fix, runMs, isForecast, track) {
  if (!map) return;
  const cat = _synopticCategory(fix.max_wind_kmh, fix.min_mslp_hpa);
  const { dateStr, dayStr, timeStr } = _fmtFixDateTime(runMs, fix.step_h);
  const windPart = fix.max_wind_kmh > 0 ? `${Math.round(fix.max_wind_kmh)} km/h` : `${Math.round(fix.min_mslp_hpa)} hPa`;
  const fcTag = isForecast ? ' (Forecast)' : '';
  const titleLine = track && track.name ? _escShelter(track.name) : `${_escShelter(dayStr)}, ${_escShelter(dateStr)} · ${_escShelter(timeStr)}`;
  const subLine = track && track.formation_chance
    ? `${_escShelter(track.formation_chance)} chance in 24h · ${_escShelter(windPart)}`
    : `${_escShelter(windPart)}${fcTag}`;
  const html = `<div style="background:${cat.color};color:${cat.text};margin:-6px -10px;padding:7px 11px;border-radius:10px;text-align:center;min-width:142px;">
    <div style="font-size:11.5px;font-weight:800;">${titleLine}</div>
    <div style="font-size:12px;font-weight:700;margin-top:1px;">${subLine}</div>
    <div style="font-size:10.5px;opacity:0.92;margin-top:1px;">${_escShelter(cat.label)}</div>
  </div>`;
  if (overlayState.synopticPopup) {
    try { overlayState.synopticPopup.remove(); } catch {}
  }
  overlayState.synopticPopup = new maplibregl.Popup({
    closeButton: false,
    closeOnClick: false,
    maxWidth: '240px',
    offset: 12,
    className: 'arus-syn-popup',
  })
    .setLngLat(coords)
    .setHTML(html)
    .addTo(map);
  const el = overlayState.synopticPopup.getElement();
  if (el) el.style.setProperty('--syn-tip-color', cat.color);
}

function _closeSynopticSelection() {
  overlayState.selectedSynopticId = null;
  if (overlayState.synopticPopup) {
    try { overlayState.synopticPopup.remove(); } catch {}
    overlayState.synopticPopup = null;
  }
  if (overlayState.synopticPanelEl) {
    overlayState.synopticPanelEl.classList.add('hidden');
  }
  if (map && map.getStyle()) {
    const empty = { type: 'FeatureCollection', features: [] };
    if (map.getSource('arus-synoptic-cone')) map.getSource('arus-synoptic-cone').setData(empty);
    if (map.getSource('arus-synoptic-tracks')) map.getSource('arus-synoptic-tracks').setData(empty);
    if (map.getSource('arus-synoptic-dots')) map.getSource('arus-synoptic-dots').setData(empty);
  }
}

function _renderSynopticSidePanel(track, runMs, targetHr) {
  if (!track) {
    _closeSynopticSelection();
    return;
  }
  if (!overlayState.synopticPanelEl) {
    const panel = document.createElement('aside');
    panel.id = 'arus-synoptic-panel';
    panel.className = 'syn-panel hidden';
    document.body.appendChild(panel);
    overlayState.synopticPanelEl = panel;
  }
  const panel = overlayState.synopticPanelEl;
  const cur = _interpSynopticFix(track, targetHr) || track.fixes[0];
  const cat = _synopticCategory(cur.max_wind_kmh || track.peak_wind_kmh, cur.min_mslp_hpa);
  const { motionText, trendText } = _synopticMotionAndTrend(track, targetHr);
  const latStr = `${Math.abs(cur.lat).toFixed(1)}°${cur.lat >= 0 ? 'N' : 'S'}`;
  const lonStr = `${Math.abs(cur.lon).toFixed(1)}°${cur.lon >= 0 ? 'E' : 'W'}`;
  const fx = (track.fixes || []).slice().reverse(); // newest forecast at top like Zoom Earth
  let closestStep = fx.length ? fx[0].step_h : 0;
  let bestDt = Infinity;
  for (const f of fx) {
    const d = Math.abs(f.step_h - targetHr);
    if (d < bestDt) { bestDt = d; closestStep = f.step_h; }
  }
  const rowsHtml = fx.map((f) => {
    const c = _synopticCategory(f.max_wind_kmh, f.min_mslp_hpa);
    const { dateStr, timeStr } = _fmtFixDateTime(runMs, f.step_h);
    const isAct = f.step_h === closestStep;
    const windStr = f.max_wind_kmh > 0 ? `${Math.round(f.max_wind_kmh)}` : '—';
    return `<tr class="${isAct ? 'active' : ''}" data-step="${f.step_h}">
      <td>${_escShelter(dateStr)}</td>
      <td>${_escShelter(timeStr)}</td>
      <td><span class="syn-type-pill" style="background:${c.color};color:${c.text};">${c.code}</span></td>
      <td style="text-align:right;font-weight:600;">${windStr}</td>
      <td style="text-align:right;color:#475569;">${Math.round(f.min_mslp_hpa)}</td>
    </tr>`;
  }).join('');

  const titleText = _synopticDisplayTitle(track, cat);
  const chanceBadge = track.formation_chance
    ? `<span style="display:inline-block;margin-left:6px;padding:1px 6px;border-radius:4px;background:#fef08a;color:#854d0e;font-size:10px;font-weight:800;">${_escShelter(track.formation_chance)} 24h</span>`
    : '';
  const srcNote = track.agency ? ` · ${_escShelter(track.agency)} + ECMWF` : ' · ECMWF';

  panel.innerHTML = `
    <div class="syn-panel-head">
      <div>
        <div class="syn-panel-title" style="color:${cat.color};">${_escShelter(titleText)}${chanceBadge}</div>
        <div class="syn-panel-sub">${_escShelter(motionText)} · ${_escShelter(trendText)} · ${latStr}, ${lonStr}${srcNote}</div>
      </div>
      <button type="button" class="syn-panel-close" aria-label="Close storm panel">&times;</button>
    </div>
    <div class="syn-table-wrap">
      <table class="syn-table">
        <thead><tr><th>Date</th><th>Time</th><th>Type</th><th style="text-align:right;">km/h</th><th style="text-align:right;">hPa</th></tr></thead>
        <tbody>${rowsHtml}</tbody>
      </table>
    </div>`;
  panel.classList.remove('hidden');

  const closeBtn = panel.querySelector('.syn-panel-close');
  if (closeBtn) closeBtn.addEventListener('click', () => _closeSynopticSelection());
  panel.querySelectorAll('tbody tr').forEach((tr) => {
    tr.addEventListener('click', () => {
      const sh = Number(tr.getAttribute('data-step'));
      const f = (track.fixes || []).find((x) => x.step_h === sh);
      if (!f) return;
      panel.querySelectorAll('tbody tr.active').forEach((r) => r.classList.remove('active'));
      tr.classList.add('active');
      _showSynopticFixCallout([f.lon, f.lat], f, runMs, f.step_h > targetHr + 1);
    });
  });
}

async function ensureSynopticData(force) {
  const now = Date.now();
  if (!force && overlayState.synopticData && (now - overlayState.synopticFetchedAt) < 15 * 60 * 1000) {
    return overlayState.synopticData;
  }
  if (overlayState.synopticLoading) return overlayState.synopticData;
  overlayState.synopticLoading = true;
  try {
    const headers = {};
    if (overlayState.synopticEtag) headers['If-None-Match'] = overlayState.synopticEtag;
    const resp = await fetch('/api/v1/weather/global/synoptic', { headers });
    if (resp.status === 304) {
      overlayState.synopticFetchedAt = now;
      return overlayState.synopticData;
    }
    if (!resp.ok) return overlayState.synopticData;
    const etag = resp.headers.get('ETag') || '';
    const data = await resp.json();
    overlayState.synopticData = data;
    overlayState.synopticEtag = etag;
    overlayState.synopticFetchedAt = now;
    return data;
  } catch {
    return overlayState.synopticData;
  } finally {
    overlayState.synopticLoading = false;
  }
}

function ensureSynopticMapLayers() {
  if (!map || !map.getStyle()) return false;
  if (!map.getSource('arus-synoptic-cone')) {
    const empty = { type: 'FeatureCollection', features: [] };
    map.addSource('arus-synoptic-cone', { type: 'geojson', data: empty });
    map.addSource('arus-synoptic-tracks', { type: 'geojson', data: empty });
    map.addSource('arus-synoptic-dots', { type: 'geojson', data: empty });

    map.addLayer({
      id: 'arus-synoptic-cone-fill',
      type: 'fill',
      source: 'arus-synoptic-cone',
      paint: { 'fill-color': '#64748b', 'fill-opacity': 0.22 },
    });
    map.addLayer({
      id: 'arus-synoptic-cone-line',
      type: 'line',
      source: 'arus-synoptic-cone',
      paint: { 'line-color': '#64748b', 'line-width': 1.2, 'line-opacity': 0.45 },
    });
    map.addLayer({
      id: 'arus-synoptic-tracks-line',
      type: 'line',
      source: 'arus-synoptic-tracks',
      layout: { 'line-cap': 'round', 'line-join': 'round' },
      paint: {
        'line-color': ['get', 'color'],
        'line-width': 3.0,
        'line-opacity': 0.95,
      },
    });
    map.addLayer({
      id: 'arus-synoptic-dots-circle',
      type: 'circle',
      source: 'arus-synoptic-dots',
      paint: {
        'circle-radius': 4.5,
        'circle-color': ['get', 'color'],
        'circle-stroke-width': 1.4,
        'circle-stroke-color': '#ffffff',
      },
    });

    if (!overlayState.synopticEventsBound) {
      overlayState.synopticEventsBound = true;
      map.on('mouseenter', 'arus-synoptic-dots-circle', (e) => {
        map.getCanvas().style.cursor = 'pointer';
        const feat = e.features && e.features[0];
        if (!feat) return;
        const p = feat.properties || {};
        const synData = overlayState.synopticData;
        const runMs = Date.parse((synData && synData.run_utc) || '');
        const targetMs = (typeof getCurrentFrameEpochMs === 'function') ? getCurrentFrameEpochMs() : Date.now();
        const targetHr = Number.isFinite(runMs) ? ((targetMs - runMs) / 3600000) : 0;
        _showSynopticFixCallout(
          feat.geometry.coordinates,
          { step_h: Number(p.step_h), max_wind_kmh: Number(p.max_wind_kmh || 0), min_mslp_hpa: Number(p.min_mslp_hpa || 1010) },
          runMs,
          Number(p.step_h) > targetHr + 1,
          null,
        );
      });
      map.on('mouseleave', 'arus-synoptic-dots-circle', () => { map.getCanvas().style.cursor = ''; });
      map.on('click', (e) => {
        if (!overlayState.selectedSynopticId) return;
        const hits = map.getLayer('arus-synoptic-dots-circle')
          ? map.queryRenderedFeatures(e.point, { layers: ['arus-synoptic-dots-circle'] })
          : [];
        if (!hits.length) _closeSynopticSelection();
      });
      document.addEventListener('keydown', (ev) => {
        if (ev.key === 'Escape' && overlayState.selectedSynopticId) _closeSynopticSelection();
      });
    }
  }
  return true;
}

function renderSynopticOverlay(force, fromToggle) {
  const countEl = $('ov-synoptic-count');
  const layerIds = [
    'arus-synoptic-cone-fill',
    'arus-synoptic-cone-line',
    'arus-synoptic-tracks-line',
    'arus-synoptic-dots-circle',
  ];
  if (!overlayState.showSynoptic) {
    if (countEl) countEl.textContent = '';
    _clearSynopticMarkers();
    if (map && map.getStyle()) {
      for (const id of layerIds) {
        if (map.getLayer(id) && map.getLayoutProperty(id, 'visibility') !== 'none') {
          map.setLayoutProperty(id, 'visibility', 'none');
        }
      }
    }
    return;
  }
  if (!overlayState.synopticData) {
    ensureSynopticData(true).then((d) => { if (d && overlayState.showSynoptic) renderSynopticOverlay(true, fromToggle); });
    return;
  }
  ensureSynopticData(false);
  if (!ensureSynopticMapLayers()) return;
  for (const id of layerIds) {
    if (map.getLayer(id) && map.getLayoutProperty(id, 'visibility') !== 'visible') {
      map.setLayoutProperty(id, 'visibility', 'visible');
    }
  }
  const data = overlayState.synopticData;
  const runMs = Date.parse(data.run_utc || '');
  const targetMs = (typeof getCurrentFrameEpochMs === 'function') ? getCurrentFrameEpochMs() : Date.now();
  const targetHr = Number.isFinite(runMs) ? ((targetMs - runMs) / 3600000) : 0;
  const key = `${data.run_utc}:${Math.round(targetHr * 4)}:${overlayState.selectedSynopticId || ''}`;
  if (!force && key === overlayState.synopticLastKey) return;
  overlayState.synopticLastKey = key;

  _clearSynopticMarkers();
  const visibleCoords = [];
  let selectedTrack = null;
  for (const v of (data.vortices || [])) {
    // Tropical-only by default (|lat| <= 30 deg) unless officially named
    const f0 = v.fixes && v.fixes[0];
    if (!f0 || (!v.name && Math.abs(f0.lat) > 30.0)) continue;
    const cur = _interpSynopticFix(v, targetHr);
    if (!cur) continue;
    const cat = _synopticCategory(cur.max_wind_kmh || v.peak_wind_kmh, cur.min_mslp_hpa);
    const el = document.createElement('div');
    el.className = 'syn-marker' + (v.track_id === overlayState.selectedSynopticId ? ' selected' : '');
    const namePill = v.name ? `<span class="syn-marker-name">${_escShelter(v.name)}</span>` : '';
    el.innerHTML = _synopticMarkerSvg(cat, v.hemisphere === 'SH') + namePill;
    el.addEventListener('click', (ev) => {
      ev.stopPropagation();
      if (overlayState.selectedSynopticId === v.track_id) {
        _closeSynopticSelection();
      } else {
        overlayState.selectedSynopticId = v.track_id;
        renderSynopticOverlay(true, false);
        _showSynopticFixCallout([cur.lon, cur.lat], cur, runMs, false, v);
      }
    });
    const mk = new maplibregl.Marker({ element: el, anchor: 'center' })
      .setLngLat([cur.lon, cur.lat])
      .addTo(map);
    overlayState.synopticMarkers.push(mk);
    visibleCoords.push([cur.lon, cur.lat]);
    if (v.track_id === overlayState.selectedSynopticId) selectedTrack = v;
  }

  const coneFeats = [];
  const trackFeats = [];
  const dotFeats = [];
  if (selectedTrack) {
    const ufw = _unwrapTrackFixes(selectedTrack.fixes || []);
    const cone = _buildForecastConePolygon(ufw, targetHr);
    if (cone) coneFeats.push(cone);
    for (let i = 0; i < ufw.length - 1; i++) {
      const a = ufw[i];
      const b = ufw[i + 1];
      const cSeg = _synopticCategory(Math.max(a.max_wind_kmh || 0, b.max_wind_kmh || 0), Math.min(a.min_mslp_hpa, b.min_mslp_hpa));
      trackFeats.push({
        type: 'Feature',
        geometry: { type: 'LineString', coordinates: [[a.ulon, a.lat], [b.ulon, b.lat]] },
        properties: { color: cSeg.color },
      });
    }
    for (const f of ufw) {
      const cf = _synopticCategory(f.max_wind_kmh, f.min_mslp_hpa);
      dotFeats.push({
        type: 'Feature',
        geometry: { type: 'Point', coordinates: [f.ulon, f.lat] },
        properties: { color: cf.color, step_h: f.step_h, max_wind_kmh: f.max_wind_kmh || 0, min_mslp_hpa: f.min_mslp_hpa },
      });
    }
    _renderSynopticSidePanel(selectedTrack, runMs, targetHr);
  } else if (overlayState.synopticPanelEl) {
    overlayState.synopticPanelEl.classList.add('hidden');
  }

  if (map.getSource('arus-synoptic-cone')) map.getSource('arus-synoptic-cone').setData({ type: 'FeatureCollection', features: coneFeats });
  if (map.getSource('arus-synoptic-tracks')) map.getSource('arus-synoptic-tracks').setData({ type: 'FeatureCollection', features: trackFeats });
  if (map.getSource('arus-synoptic-dots')) map.getSource('arus-synoptic-dots').setData({ type: 'FeatureCollection', features: dotFeats });
  if (countEl) countEl.textContent = visibleCoords.length ? String(visibleCoords.length) : '';
  if (fromToggle && map && visibleCoords.length && map.getZoom() > 5.8) {
    const b = map.getBounds();
    const anyInView = visibleCoords.some((c) => b && b.contains(c));
    if (!anyInView) map.easeTo({ zoom: 4.0, duration: 750 });
  }
}

function renderWeatherOverlay(force) {
  renderFlashFloodOverlay(force);
  renderSynopticOverlay(force);
  const cvs = ensureWeatherCanvases();
  if (!cvs || !map) return;
  const rcv = cvs.rainCanvas;
  const wcv = cvs.windCanvas;
  const rect = map.getContainer().getBoundingClientRect();
  const w = Math.max(1, Math.round(rect.width));
  const h = Math.max(1, Math.round(rect.height));
  if (rcv.width !== w || rcv.height !== h) {
    rcv.width = w; rcv.height = h;
    wcv.width = w; wcv.height = h;
  }
  const rctx = rcv.getContext('2d');
  rcv.style.pointerEvents = 'none';
  wcv.style.pointerEvents = 'none';
  const simWxOpacity = state.profile === 'researcher' ? '0.40' : '1';
  rcv.style.opacity = simWxOpacity;
  wcv.style.opacity = state.profile === 'researcher' ? '0.65' : '1';
  if (!overlayState.showWeather) {
    rctx.clearRect(0, 0, w, h);
    stopWindLoop();
    wxAnim.lastKey = '';
    return;
  }

  // In Simulate mode, render the SIMULATION's rainfall and wind strictly over the simulated domain (0.2ms, zero global mismatch)
  if (state.profile === 'researcher') {
    const simRain = computeViewportAvgRainMmHr();
    const bounds = state.grid?.metadata?.wgs84_bounds || null;
    const ctrS = map.getCenter();
    const zS = map.getZoom();
    const sKey = `sim:${simRain.toFixed(2)}:${(state.simConfig.windX || 0).toFixed(1)}:${ctrS.lng.toFixed(3)}:${ctrS.lat.toFixed(3)}:${zS.toFixed(2)}:${w}x${h}`;
    if (!force && wxAnim.lastKey === sKey) return;
    wxAnim.lastKey = sKey;

    rctx.clearRect(0, 0, w, h);
    const rgba = ecmwfRainHrRgba(simRain);
    if (rgba && simRain > 0.05) {
      let x0 = 0, y0 = 0, rw = w, rh = h;
      if (Array.isArray(bounds) && bounds.length === 4) {
        const pTL = map.project([bounds[0], bounds[3]]);
        const pBR = map.project([bounds[2], bounds[1]]);
        x0 = Math.max(0, Math.min(pTL.x, pBR.x));
        y0 = Math.max(0, Math.min(pTL.y, pBR.y));
        rw = Math.max(0, Math.min(w, Math.max(pTL.x, pBR.x)) - x0);
        rh = Math.max(0, Math.min(h, Math.max(pTL.y, pBR.y)) - y0);
      }
      if (rw > 1 && rh > 1) {
        rctx.fillStyle = `rgba(${rgba[0]},${rgba[1]},${rgba[2]},${(rgba[3] / 255).toFixed(3)})`;
        rctx.fillRect(x0, y0, rw, rh);
      }
    }
    const gwS = 24, ghS = 16;
    const uF = new Float32Array(gwS * ghS);
    const vF = new Float32Array(gwS * ghS);
    const spdScaleS = Math.min(0.15, Math.max(0.05, 0.035 + zS * 0.014));
    const simUx = (Number(state.simConfig.windX) || (simRain > 0.5 ? 6.0 : 2.0)) * spdScaleS;
    const simVy = (simRain > 0.5 ? 2.5 : 0.6) * spdScaleS;
    uF.fill(simUx);
    vF.fill(simVy);
    wxAnim.field = { gw: gwS, gh: ghS, u: uF, v: vF };
    startWindLoop();
    return;
  }

  if (!wxAnim.meta) {
    ensureGlobalWeatherMeta();
    return;
  }
  const { s0, s1, alpha } = pickGlobalStepBracket(wxAnim.meta);
  const tex0 = wxAnim.stepCache.get(s0);
  const tex1 = s1 !== s0 ? wxAnim.stepCache.get(s1) : tex0;
  if (!tex0) ensureGlobalWeatherStep(s0);
  if (s1 !== s0 && !tex1) ensureGlobalWeatherStep(s1);
  const tex = tex0 || tex1;
  if (!tex) return;
  const blendBoth = Boolean(tex0 && tex1 && tex0 !== tex1 && alpha > 0.001 && tex0.width === tex1.width && tex0.height === tex1.height);

  const ctr = map.getCenter();
  const regBr = wxAnim.regMeta ? pickRegionalStepBracket(wxAnim.regMeta) : null;
  const regTex0 = regBr ? wxAnim.regStepCache?.get(regBr.s0) : null;
  const regTex1 = regBr && regBr.s1 !== regBr.s0 ? wxAnim.regStepCache?.get(regBr.s1) : regTex0;
  if (regBr && !regTex0) ensureRegionalWeatherStep(regBr.s0);
  if (regBr && regBr.s1 !== regBr.s0 && !regTex1) ensureRegionalWeatherStep(regBr.s1);
  const regKey = regBr ? `r:${regBr.s0}-${regBr.s1}:${regBr.alpha.toFixed(2)}:${regTex0 ? 1 : 0}${regTex1 ? 1 : 0}` : 'r:0';
  const key = `g:${s0}-${s1}:${blendBoth ? alpha.toFixed(2) : (tex0 ? '0' : '1')}:${regKey}:${ctr.lng.toFixed(3)}:${ctr.lat.toFixed(3)}:${map.getZoom().toFixed(2)}:${w}x${h}`;
  if (!force && wxAnim.lastKey === key) return;
  wxAnim.lastKey = key;

  // True geographic (lon, lat) projection (320x200 when 2.8 km regional radar is active for crisp smooth contours)
  const gw = (regBr && (regTex0 || regTex1)) ? 320 : 160;
  const gh = (regBr && (regTex0 || regTex1)) ? 200 : 100;
  const cellCount = gw * gh;

  if (!wxAnim.offCanvas || wxAnim.offCanvas.width !== gw || wxAnim.offCanvas.height !== gh) {
    wxAnim.offCanvas = document.createElement('canvas');
    wxAnim.offCanvas.width = gw;
    wxAnim.offCanvas.height = gh;
    wxAnim.offCtx = wxAnim.offCanvas.getContext('2d');
    wxAnim.imgData = wxAnim.offCtx.createImageData(gw, gh);
    wxAnim.stormCanvas = document.createElement('canvas');
    wxAnim.stormCanvas.width = gw;
    wxAnim.stormCanvas.height = gh;
    wxAnim.stormCtx = wxAnim.stormCanvas.getContext('2d');
    wxAnim.stormImgData = wxAnim.stormCtx.createImageData(gw, gh);
    wxAnim.uField = new Float32Array(cellCount);
    wxAnim.vField = new Float32Array(cellCount);
  }
  const off = wxAnim.offCanvas;
  const octx = wxAnim.offCtx;
  const img = wxAnim.imgData;
  const out = img.data;
  out.fill(0);

  const stormOff = wxAnim.stormCanvas;
  const soctx = wxAnim.stormCtx;
  const stormImg = wxAnim.stormImgData;
  const stormOut = stormImg.data;
  stormOut.fill(0);

  const uField = wxAnim.uField;
  const vField = wxAnim.vField;
  uField.fill(0);
  vField.fill(0);

  const tw = tex.width;
  const th = tex.height;
  const td = tex.data;
  const td1 = blendBoth ? tex1.data : null;
  const uMin = wxAnim.meta.u_range_ms ? wxAnim.meta.u_range_ms[0] : -40;
  const uSpan = wxAnim.meta.u_range_ms ? (wxAnim.meta.u_range_ms[1] - uMin) : 80;
  const vMin = wxAnim.meta.v_range_ms ? wxAnim.meta.v_range_ms[0] : -40;
  const vSpan = wxAnim.meta.v_range_ms ? (wxAnim.meta.v_range_ms[1] - vMin) : 80;
  const tpMax = Number(wxAnim.meta.tp3h_max_mm || 60);
  const zoom = map.getZoom();
  const spdScale = Math.min(0.15, Math.max(0.05, 0.035 + zoom * 0.014));
  let hasStorm = false;

  const pc = ensureGlobalProjCache(gw, gh, w, h, tw, th);

  const { i00: pI00, i10: pI10, i01: pI01, i11: pI11, w00: pW00, w10: pW10, w01: pW01, w11: pW11, valid: pValid } = pc;
  const oneMinusAlpha = 1 - alpha;
  const regActive = Boolean(regBr && (regTex0 || regTex1) && wxAnim.regMeta?.bounds?.length === 4);
  const regB = regActive ? wxAnim.regMeta.bounds : null;
  const regMax = regActive ? Number(wxAnim.regMeta.max_mm_hr || 60.0) : 60.0;
  const regA = regTex0 || regTex1;
  const regBlend = Boolean(regTex0 && regTex1 && regTex0 !== regTex1 && regBr.alpha > 0.001);
  const flatNorthReg = regActive && Math.abs(map.getPitch()) < 0.01 && Math.abs(map.getBearing()) < 0.01;
  const tlReg = flatNorthReg ? map.unproject([0, 0]) : null;
  const brReg = flatNorthReg ? map.unproject([w, h]) : null;
  const toMercYReg = (latDeg) => Math.log(Math.tan(Math.PI / 4 + Math.max(-85.0511, Math.min(85.0511, latDeg)) * Math.PI / 360));
  const mercTopReg = flatNorthReg ? toMercYReg(tlReg.lat) : 0;
  const mercSpanReg = flatNorthReg ? (toMercYReg(brReg.lat) - mercTopReg) : 0;
  const lonWReg = flatNorthReg ? tlReg.lng : 0;
  const lonSpanReg = flatNorthReg ? (brReg.lng - tlReg.lng) : 0;

  for (let gi = 0; gi < cellCount; gi++) {
    if (!pValid[gi]) continue;
    const i00 = pI00[gi];
    const i10 = pI10[gi];
    const i01 = pI01[gi];
    const i11 = pI11[gi];
    const w00 = pW00[gi];
    const w10 = pW10[gi];
    const w01 = pW01[gi];
    const w11 = pW11[gi];

    let rB = td[i00]*w00 + td[i10]*w10 + td[i01]*w01 + td[i11]*w11;
    let gB = td[i00+1]*w00 + td[i10+1]*w10 + td[i01+1]*w01 + td[i11+1]*w11;
    const bB0 = td[i00+2]*w00 + td[i10+2]*w10 + td[i01+2]*w01 + td[i11+2]*w11;
    const f0 = bB0 / 255.0;
    let mmHr = (f0 * f0 * tpMax) / 3.0;
    if (td1) {
      const rB1 = td1[i00]*w00 + td1[i10]*w10 + td1[i01]*w01 + td1[i11]*w11;
      const gB1 = td1[i00+1]*w00 + td1[i10+1]*w10 + td1[i01+1]*w01 + td1[i11+1]*w11;
      const bB1 = td1[i00+2]*w00 + td1[i10+2]*w10 + td1[i01+2]*w01 + td1[i11+2]*w11;
      const f1 = bB1 / 255.0;
      const mmHr1 = (f1 * f1 * tpMax) / 3.0;
      rB = rB * oneMinusAlpha + rB1 * alpha;
      gB = gB * oneMinusAlpha + gB1 * alpha;
      mmHr = mmHr * oneMinusAlpha + mmHr1 * alpha;
    }
    if (regActive) {
      const gy = Math.floor(gi / gw);
      const gx = gi - gy * gw;
      let lng, lat;
      if (flatNorthReg) {
        lng = lonWReg + ((gx + 0.5) / gw) * lonSpanReg;
        const my = mercTopReg + ((gy + 0.5) / gh) * mercSpanReg;
        lat = (2 * Math.atan(Math.exp(my)) - Math.PI / 2) * 180 / Math.PI;
      } else {
        const ll = map.unproject([((gx + 0.5) / gw) * w, ((gy + 0.5) / gh) * h]);
        lng = ll.lng; lat = ll.lat;
      }
      if (lng >= regB[0] && lng <= regB[2] && lat >= regB[1] && lat <= regB[3]) {
        const rtw = regA.width, rth = regA.height;
        const cf = Math.max(0, Math.min(rtw - 1, ((lng - regB[0]) / (regB[2] - regB[0])) * rtw - 0.5));
        const rf = Math.max(0, Math.min(rth - 1, ((regB[3] - lat) / (regB[3] - regB[1])) * rth - 0.5));
        const rc0 = Math.floor(cf), rc1 = Math.min(rtw - 1, rc0 + 1);
        const rr0 = Math.floor(rf), rr1 = Math.min(rth - 1, rr0 + 1);
        const rtx = cf - rc0, rty = rf - rr0;
        const rw00 = (1 - rtx) * (1 - rty), rw10 = rtx * (1 - rty), rw01 = (1 - rtx) * rty, rw11 = rtx * rty;
        const ri00 = (rr0 * rtw + rc0) * 4, ri10 = (rr0 * rtw + rc1) * 4, ri01 = (rr1 * rtw + rc0) * 4, ri11 = (rr1 * rtw + rc1) * 4;
        const sampleReg = (d) => {
          const bv = d[ri00] * rw00 + d[ri10] * rw10 + d[ri01] * rw01 + d[ri11] * rw11;
          const fv = bv / 255.0;
          return fv * fv * regMax;
        };
        const regMm = regBlend
          ? sampleReg(regTex0.data) * (1 - regBr.alpha) + sampleReg(regTex1.data) * regBr.alpha
          : sampleReg(regA.data);
        const dxR = Math.min(lng - regB[0], regB[2] - lng);
        const dyR = Math.min(lat - regB[1], regB[3] - lat);
        const wxR = dxR >= 1.5 ? 1.0 : 0.5 * (1.0 - Math.cos(Math.PI * dxR / 1.5));
        const wyR = dyR >= 1.5 ? 1.0 : 0.5 * (1.0 - Math.cos(Math.PI * dyR / 1.5));
        const rwBlend = wxR * wyR * regBr.tw;
        mmHr = regMm * rwBlend + mmHr * (1 - rwBlend);
      }
    }

    const uMs = uMin + (rB / 255.0) * uSpan;
    const vMs = vMin + (gB / 255.0) * vSpan;

    // Exact screen-space velocity scaled calmly by zoom: +u = east (+x), +v = north (-y)
    uField[gi] = uMs * spdScale;
    vField[gi] = -vMs * spdScale;

    const rgba = ecmwfRainHrRgba(mmHr);
    if (rgba) {
      const pi = gi * 4;
      out[pi] = rgba[0];
      out[pi + 1] = rgba[1];
      out[pi + 2] = rgba[2];
      out[pi + 3] = rgba[3];
      if (mmHr >= 8.0) {
        hasStorm = true;
        const intensity = Math.min(1.0, (mmHr - 8.0) / 12.0);
        stormOut[pi] = 255;
        stormOut[pi + 1] = 255;
        stormOut[pi + 2] = 235;
        stormOut[pi + 3] = Math.round(intensity * 215);
      }
    }
  }
  octx.putImageData(img, 0, 0);

  rctx.clearRect(0, 0, w, h);
  rctx.fillStyle = 'rgba(15, 23, 42, 0.24)';
  rctx.fillRect(0, 0, w, h);
  rctx.save();
  rctx.imageSmoothingEnabled = true;
  rctx.imageSmoothingQuality = 'high';
  rctx.drawImage(off, 0, 0, w, h);
  rctx.restore();

  // Tiled fine monochrome lightning hatch masked smoothly by convective intensity (>= 2.5 mm/hr)
  if (hasStorm) {
    if (!wxAnim.boltTile) {
      const tile = document.createElement('canvas');
      tile.width = 18;
      tile.height = 18;
      const tctx = tile.getContext('2d');
      const drawBolt = (ox, oy) => {
        tctx.beginPath();
        tctx.moveTo(ox + 2.6, oy + 0.2);
        tctx.lineTo(ox + 0.3, oy + 4.3);
        tctx.lineTo(ox + 2.3, oy + 4.3);
        tctx.lineTo(ox + 1.2, oy + 8.0);
        tctx.lineTo(ox + 4.3, oy + 3.5);
        tctx.lineTo(ox + 2.3, oy + 3.5);
        tctx.closePath();
        tctx.fill();
      };
      tctx.fillStyle = 'rgba(255, 255, 236, 0.92)';
      drawBolt(2, 1);
      drawBolt(11, 10);
      wxAnim.boltTile = tile;
    }
    soctx.putImageData(stormImg, 0, 0);
    if (!wxAnim.stormCompCanvas || wxAnim.stormCompCanvas.width !== w || wxAnim.stormCompCanvas.height !== h) {
      wxAnim.stormCompCanvas = document.createElement('canvas');
      wxAnim.stormCompCanvas.width = w;
      wxAnim.stormCompCanvas.height = h;
      wxAnim.stormCompCtx = wxAnim.stormCompCanvas.getContext('2d');
    }
    const sc = wxAnim.stormCompCanvas;
    const sctx = wxAnim.stormCompCtx;
    sctx.save();
    sctx.globalCompositeOperation = 'source-over';
    sctx.clearRect(0, 0, w, h);
    sctx.imageSmoothingEnabled = true;
    sctx.drawImage(stormOff, 0, 0, w, h);
    sctx.globalCompositeOperation = 'source-in';
    const pat = sctx.createPattern(wxAnim.boltTile, 'repeat');
    if (pat) {
      sctx.fillStyle = pat;
      sctx.fillRect(0, 0, w, h);
      rctx.drawImage(sc, 0, 0);
    }
    sctx.restore();
  }

  wxAnim.field = { gw, gh, u: uField, v: vField, w, h };
  if (wxAnim.particles.length === 0) {
    const count = Math.min(540, Math.max(280, Math.round((w * h) / 2400)));
    for (let i = 0; i < count; i++) {
      wxAnim.particles.push({
        x: Math.random() * w,
        y: Math.random() * h,
        age: Math.random() * 70,
      });
    }
  } else if (force) {
    const wctx = wcv.getContext('2d');
    wctx.clearRect(0, 0, w, h);
  }
  startWindLoop();
  const rainEl = $('lm-rain');
  if (rainEl && typeof computeViewportAvgRainMmHr === 'function') {
    rainEl.textContent = fmtRain(computeViewportAvgRainMmHr(), 1);
  }
}

if (document.readyState === 'loading') {
  document.addEventListener('DOMContentLoaded', bootStudio);
} else {
  bootStudio();
}
