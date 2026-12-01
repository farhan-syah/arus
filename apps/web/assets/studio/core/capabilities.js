// Capability and resource-budget store hydrated from GET /api/v1/config.

export const DEFAULT_CAPABILITIES = Object.freeze({
  max_project_count: 2,
  max_resident_slots: 2,
  max_running_simulations: 1,
  max_frame_cache_bytes: 128 * 1024 * 1024,
  max_gpu_bytes: 64 * 1024 * 1024,
  max_sim_cells_webgpu: 65536,
  max_sim_cells_server: 16384,
  allow_prescribed_bed_events: false,
  compute_backend: 'webgpu-wasm',
  allow_simulation: true,
  mode: 'local',
  hydrated: false,
});

function positiveInt(val, fallback) {
  const n = Number(val);
  return Number.isFinite(n) && n >= 1 ? Math.floor(n) : fallback;
}

export function createCapabilitiesStore() {
  let state = { ...DEFAULT_CAPABILITIES };

  function get() {
    return { ...state };
  }

  function hydrate(cfg) {
    if (!cfg || typeof cfg !== 'object') {
      return get();
    }
    const allowSim = typeof cfg.features?.allow_simulation === 'boolean'
      ? cfg.features.allow_simulation
      : (typeof cfg.allow_simulation === 'boolean' ? cfg.allow_simulation : state.allow_simulation);
    const serverCellsFromLimits = positiveInt(cfg.limits?.max_interactive_cells, state.max_sim_cells_server);
    const maxServerCells = positiveInt(cfg.max_sim_cells_server, serverCellsFromLimits);

    state = {
      max_project_count: positiveInt(cfg.max_project_count, state.max_project_count),
      max_resident_slots: positiveInt(cfg.max_resident_slots, state.max_resident_slots),
      max_running_simulations: positiveInt(cfg.max_running_simulations, state.max_running_simulations),
      max_frame_cache_bytes: positiveInt(cfg.max_frame_cache_bytes, state.max_frame_cache_bytes),
      max_gpu_bytes: positiveInt(cfg.max_gpu_bytes, state.max_gpu_bytes),
      max_sim_cells_webgpu: positiveInt(cfg.max_sim_cells_webgpu, state.max_sim_cells_webgpu),
      max_sim_cells_server: maxServerCells,
      allow_prescribed_bed_events: typeof cfg.allow_prescribed_bed_events === 'boolean'
        ? cfg.allow_prescribed_bed_events
        : state.allow_prescribed_bed_events,
      compute_backend: typeof cfg.compute_backend === 'string' && cfg.compute_backend.trim()
        ? cfg.compute_backend.trim()
        : state.compute_backend,
      allow_simulation: allowSim,
      mode: typeof cfg.mode === 'string' && cfg.mode.trim() ? cfg.mode.trim() : state.mode,
      hydrated: true,
    };
    return get();
  }

  function maxCellsForBackend(backend) {
    if (backend === 'webgpu') {
      return state.max_sim_cells_webgpu;
    }
    return state.max_sim_cells_server;
  }

  return { get, hydrate, maxCellsForBackend };
}
