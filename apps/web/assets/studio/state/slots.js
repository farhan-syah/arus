// SimulationSlot manager, fidelity preset resolution, .arusproj.json serialization,
// and honest A-vs-B adverse-impact computation.

export const PROJECT_SCHEMA_VERSION = 1;

export const FIDELITY_PRESETS = Object.freeze({
  rapid: Object.freeze({
    id: 'rapid',
    label: 'Rapid (64×56)',
    cols: 64,
    rows: 56,
    cells: 64 * 56,
  }),
  balanced: Object.freeze({
    id: 'balanced',
    label: 'Balanced (128×128)',
    cols: 128,
    rows: 128,
    cells: 128 * 128,
  }),
  detailed: Object.freeze({
    id: 'detailed',
    label: 'Detailed (256×256)',
    cols: 256,
    rows: 256,
    cells: 256 * 256,
  }),
});

const PRESET_ORDER = [
  FIDELITY_PRESETS.rapid,
  FIDELITY_PRESETS.balanced,
  FIDELITY_PRESETS.detailed,
];

export function resolveFidelityPreset(presetId, { maxCells = 16384, backend = 'server' } = {}) {
  const cap = Number.isFinite(Number(maxCells)) && Number(maxCells) >= 1
    ? Math.floor(Number(maxCells))
    : 16384;
  const requested = FIDELITY_PRESETS[presetId] || FIDELITY_PRESETS.balanced;
  if (requested.cells <= cap) {
    return {
      requested: requested.id,
      applied: requested.id,
      clamped: false,
      cols: requested.cols,
      rows: requested.rows,
      cells: requested.cells,
      backend,
      note: `${requested.label} · ${backend}`,
    };
  }
  let applied = FIDELITY_PRESETS.rapid;
  for (const candidate of PRESET_ORDER) {
    if (candidate.cells <= cap) {
      applied = candidate;
    }
  }
  return {
    requested: requested.id,
    applied: applied.id,
    clamped: true,
    cols: applied.cols,
    rows: applied.rows,
    cells: applied.cells,
    backend,
    note: `Clamped ${requested.label} → ${applied.label} (<= ${cap.toLocaleString()} cells on ${backend})`,
  };
}

function extractDepthArray(frameOrArray) {
  if (!frameOrArray) return null;
  if (ArrayBuffer.isView(frameOrArray) || Array.isArray(frameOrArray)) {
    return frameOrArray;
  }
  if (frameOrArray.depth && (ArrayBuffer.isView(frameOrArray.depth) || Array.isArray(frameOrArray.depth))) {
    return frameOrArray.depth;
  }
  if (frameOrArray.max_depth_m && (ArrayBuffer.isView(frameOrArray.max_depth_m) || Array.isArray(frameOrArray.max_depth_m))) {
    return frameOrArray.max_depth_m;
  }
  return null;
}

export function computeAdverseImpactSummary(baselineFrame, variantFrame, dxM, cutoffM = 0.08) {
  const baseArr = extractDepthArray(baselineFrame);
  const varArr = extractDepthArray(variantFrame);
  const dx = Number.isFinite(Number(dxM)) && Number(dxM) > 0 ? Number(dxM) : 30.0;
  const cut = Number.isFinite(Number(cutoffM)) && Number(cutoffM) > 0 ? Number(cutoffM) : 0.08;
  const cellAreaKm2 = (dx * dx) / 1e6;

  if (!baseArr || !varArr) {
    return {
      baselineFloodedKm2: 0,
      variantFloodedKm2: 0,
      areaReductionPct: 0,
      peakDepthDeltaM: 0,
      newlyFloodedKm2: 0,
      maxIncreaseM: 0,
    };
  }

  const n = Math.min(baseArr.length, varArr.length);
  let baselineFloodedCells = 0;
  let variantFloodedCells = 0;
  let newlyFloodedCells = 0;
  let baselinePeakM = 0;
  let variantPeakM = 0;
  let maxIncreaseM = 0;

  for (let i = 0; i < n; i++) {
    const b = Math.max(0, Number(baseArr[i]) || 0);
    const v = Math.max(0, Number(varArr[i]) || 0);
    const bWet = b >= cut;
    const vWet = v >= cut;
    if (bWet) baselineFloodedCells += 1;
    if (vWet) variantFloodedCells += 1;
    if (!bWet && vWet) newlyFloodedCells += 1;
    if (b > baselinePeakM) baselinePeakM = b;
    if (v > variantPeakM) variantPeakM = v;
    const inc = v - b;
    if (inc > maxIncreaseM) maxIncreaseM = inc;
  }

  const baselineFloodedKm2 = baselineFloodedCells * cellAreaKm2;
  const variantFloodedKm2 = variantFloodedCells * cellAreaKm2;
  const newlyFloodedKm2 = newlyFloodedCells * cellAreaKm2;
  const areaReductionPct = baselineFloodedCells > 0
    ? ((baselineFloodedCells - variantFloodedCells) / baselineFloodedCells) * 100
    : 0;
  const peakDepthDeltaM = variantPeakM - baselinePeakM;

  return {
    baselineFloodedKm2,
    variantFloodedKm2,
    areaReductionPct,
    peakDepthDeltaM,
    newlyFloodedKm2,
    maxIncreaseM,
  };
}

const VALID_ROLES = new Set(['context', 'active', 'baseline', 'variant']);

function cloneSlot(slot) {
  return {
    id: slot.id,
    role: slot.role,
    label: slot.label,
    runId: slot.runId,
    status: slot.status,
    fidelityPreset: slot.fidelityPreset,
    config: slot.config ? { ...slot.config } : null,
    provenance: slot.provenance ? { ...slot.provenance } : null,
    createdAt: slot.createdAt,
    updatedAt: slot.updatedAt,
    active: Boolean(slot.active),
  };
}

export function createSlotManager(bus, capabilities) {
  let slots = [];
  let seq = 0;

  function maxResidentSlots() {
    const cap = capabilities?.get?.()?.max_resident_slots;
    return Number.isFinite(Number(cap)) && Number(cap) >= 1 ? Math.floor(Number(cap)) : 2;
  }

  function emitChanged(reason) {
    if (bus && typeof bus.emit === 'function') {
      bus.emit('slots:changed', {
        reason,
        slots: slots.map(cloneSlot),
        activeSlot: getActiveSlot(),
      });
    }
  }

  function getActiveSlot() {
    const found = slots.find((s) => s.active);
    return found ? cloneSlot(found) : null;
  }

  function listSlots() {
    return slots.map(cloneSlot);
  }

  function setActiveSlot(id) {
    const target = slots.find((s) => s.id === id);
    if (!target) return null;
    for (const s of slots) {
      s.active = s.id === id;
    }
    emitChanged('activate');
    return cloneSlot(target);
  }

  function addSlot(input = {}) {
    const now = new Date().toISOString();
    const id = typeof input.id === 'string' && input.id.trim()
      ? input.id.trim()
      : `slot-${++seq}`;
    const existingIdx = slots.findIndex((s) => s.id === id);
    if (existingIdx !== -1) {
      return updateSlot(id, input);
    }

    const limit = maxResidentSlots();
    while (slots.length >= limit) {
      let evictIdx = slots.findIndex((s) => !s.active);
      if (evictIdx === -1) evictIdx = 0;
      const [evicted] = slots.splice(evictIdx, 1);
      if (bus && typeof bus.emit === 'function') {
        bus.emit('slots:evicted', { slot: cloneSlot(evicted) });
      }
    }

    const role = VALID_ROLES.has(input.role) ? input.role : 'active';
    const makeActive = input.active === true || slots.length === 0;
    if (makeActive) {
      for (const s of slots) s.active = false;
    }

    const slot = {
      id,
      role,
      label: typeof input.label === 'string' && input.label.trim() ? input.label.trim() : id,
      runId: input.runId != null ? String(input.runId) : null,
      status: typeof input.status === 'string' ? input.status : 'ready',
      fidelityPreset: FIDELITY_PRESETS[input.fidelityPreset] ? input.fidelityPreset : 'balanced',
      config: input.config && typeof input.config === 'object' ? { ...input.config } : null,
      provenance: input.provenance && typeof input.provenance === 'object' ? { ...input.provenance } : null,
      createdAt: typeof input.createdAt === 'string' ? input.createdAt : now,
      updatedAt: now,
      active: makeActive,
    };
    slots.push(slot);
    emitChanged('add');
    return cloneSlot(slot);
  }

  function updateSlot(id, patch = {}) {
    const target = slots.find((s) => s.id === id);
    if (!target) return null;
    if (VALID_ROLES.has(patch.role)) target.role = patch.role;
    if (typeof patch.label === 'string' && patch.label.trim()) target.label = patch.label.trim();
    if (patch.runId !== undefined) target.runId = patch.runId != null ? String(patch.runId) : null;
    if (typeof patch.status === 'string') target.status = patch.status;
    if (FIDELITY_PRESETS[patch.fidelityPreset]) target.fidelityPreset = patch.fidelityPreset;
    if (patch.config !== undefined) {
      target.config = patch.config && typeof patch.config === 'object' ? { ...patch.config } : null;
    }
    if (patch.provenance !== undefined) {
      target.provenance = patch.provenance && typeof patch.provenance === 'object' ? { ...patch.provenance } : null;
    }
    if (patch.active === true) {
      for (const s of slots) s.active = s.id === id;
    }
    target.updatedAt = new Date().toISOString();
    emitChanged('update');
    return cloneSlot(target);
  }

  function removeSlot(id) {
    const idx = slots.findIndex((s) => s.id === id);
    if (idx === -1) return false;
    const [removed] = slots.splice(idx, 1);
    if (removed.active && slots.length > 0) {
      slots[slots.length - 1].active = true;
    }
    emitChanged('remove');
    return true;
  }

  function exportProjectJson({ title = 'ARUS Studio Project', center = null } = {}) {
    const active = getActiveSlot();
    return {
      schema_version: PROJECT_SCHEMA_VERSION,
      exported_at: new Date().toISOString(),
      title: String(title || 'ARUS Studio Project'),
      center: center && Number.isFinite(Number(center.lat)) && Number.isFinite(Number(center.lon))
        ? { lat: Number(center.lat), lon: Number(center.lon) }
        : null,
      active_slot_id: active ? active.id : null,
      slots: slots.map(cloneSlot),
    };
  }

  function importProjectJson(obj) {
    if (!obj || typeof obj !== 'object') {
      throw new Error('Invalid project JSON: expected an object');
    }
    if (obj.schema_version !== PROJECT_SCHEMA_VERSION) {
      throw new Error(
        `Unsupported project schema_version ${obj.schema_version} (expected ${PROJECT_SCHEMA_VERSION})`,
      );
    }
    if (!Array.isArray(obj.slots)) {
      throw new Error('Invalid project JSON: slots must be an array');
    }

    const limit = maxResidentSlots();
    const truncated = obj.slots.length > limit;
    const incoming = obj.slots.slice(-limit);
    const now = new Date().toISOString();

    slots = incoming.map((raw, idx) => ({
      id: typeof raw?.id === 'string' && raw.id.trim() ? raw.id.trim() : `slot-${++seq}`,
      role: VALID_ROLES.has(raw?.role) ? raw.role : 'active',
      label: typeof raw?.label === 'string' && raw.label.trim() ? raw.label.trim() : `Slot ${idx + 1}`,
      runId: raw?.runId != null ? String(raw.runId) : null,
      status: typeof raw?.status === 'string' ? raw.status : 'ready',
      fidelityPreset: FIDELITY_PRESETS[raw?.fidelityPreset] ? raw.fidelityPreset : 'balanced',
      config: raw?.config && typeof raw.config === 'object' ? { ...raw.config } : null,
      provenance: raw?.provenance && typeof raw.provenance === 'object' ? { ...raw.provenance } : null,
      createdAt: typeof raw?.createdAt === 'string' ? raw.createdAt : now,
      updatedAt: typeof raw?.updatedAt === 'string' ? raw.updatedAt : now,
      active: false,
    }));

    if (slots.length > 0) {
      const preferred = slots.find((s) => s.id === obj.active_slot_id);
      (preferred || slots[slots.length - 1]).active = true;
    }
    emitChanged('import');
    return { imported: slots.length, truncated };
  }

  return {
    addSlot,
    updateSlot,
    removeSlot,
    setActiveSlot,
    getActiveSlot,
    listSlots,
    exportProjectJson,
    importProjectJson,
  };
}
