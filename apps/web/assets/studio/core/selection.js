// Shared selection store for map locations, gauges, interventions, cross-sections, and simulations.

export const SELECTION_KINDS = Object.freeze([
  'none',
  'location',
  'gauge',
  'intervention',
  'cross_section',
  'simulation',
]);

const VALID_KINDS = new Set(SELECTION_KINDS);

function normalizeSelection(input) {
  if (!input || typeof input !== 'object') {
    return { kind: 'none', id: null, lat: null, lon: null, data: null };
  }
  const kind = VALID_KINDS.has(input.kind) ? input.kind : 'none';
  if (kind === 'none') {
    return { kind: 'none', id: null, lat: null, lon: null, data: null };
  }
  const id = input.id != null ? String(input.id) : null;
  const lat = Number.isFinite(Number(input.lat)) ? Number(input.lat) : null;
  const lon = Number.isFinite(Number(input.lon)) ? Number(input.lon) : null;
  const data = input.data !== undefined ? input.data : null;
  return { kind, id, lat, lon, data };
}

export function createSelectionStore(bus) {
  let current = { kind: 'none', id: null, lat: null, lon: null, data: null };

  function get() {
    return { ...current };
  }

  function set(nextInput) {
    const prev = { ...current };
    current = normalizeSelection(nextInput);
    const snapshot = { ...current };
    if (bus && typeof bus.emit === 'function') {
      bus.emit('selection:changed', { prev, current: snapshot });
    }
    return snapshot;
  }

  function clear() {
    return set({ kind: 'none', id: null, lat: null, lon: null, data: null });
  }

  return { get, set, clear };
}
