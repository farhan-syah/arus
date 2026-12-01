// Lightweight typed event bus for ARUS Studio modules.

export function createEventBus() {
  const listeners = new Map();

  function on(type, fn) {
    if (typeof type !== 'string' || !type || typeof fn !== 'function') {
      return () => {};
    }
    let set = listeners.get(type);
    if (!set) {
      set = new Set();
      listeners.set(type, set);
    }
    set.add(fn);
    return () => off(type, fn);
  }

  function off(type, fn) {
    const set = listeners.get(type);
    if (!set) return;
    set.delete(fn);
    if (set.size === 0) listeners.delete(type);
  }

  function emit(type, payload) {
    const set = listeners.get(type);
    if (!set || set.size === 0) return;
    for (const fn of Array.from(set)) {
      try {
        fn(payload);
      } catch (err) {
        if (typeof console !== 'undefined' && typeof console.error === 'function') {
          console.error(`[arus/events] listener error for "${type}":`, err);
        }
      }
    }
  }

  function clear() {
    listeners.clear();
  }

  return { on, off, emit, clear };
}
