// Generic non-destructive Undo/Redo history stack.

export function createHistoryStack({ maxDepth = 50 } = {}) {
  const limit = Number.isFinite(Number(maxDepth)) && Number(maxDepth) >= 1
    ? Math.floor(Number(maxDepth))
    : 50;
  let undoStack = [];
  let redoStack = [];

  function push(entry) {
    undoStack.push(entry);
    if (undoStack.length > limit) {
      undoStack = undoStack.slice(undoStack.length - limit);
    }
    redoStack = [];
    return undoStack.length;
  }

  function undo() {
    if (undoStack.length === 0) return null;
    const entry = undoStack.pop();
    redoStack.push(entry);
    return entry;
  }

  function redo() {
    if (redoStack.length === 0) return null;
    const entry = redoStack.pop();
    undoStack.push(entry);
    return entry;
  }

  function canUndo() {
    return undoStack.length > 0;
  }

  function canRedo() {
    return redoStack.length > 0;
  }

  function peekUndo() {
    return undoStack.length > 0 ? undoStack[undoStack.length - 1] : null;
  }

  function peekRedo() {
    return redoStack.length > 0 ? redoStack[redoStack.length - 1] : null;
  }

  function size() {
    return { undo: undoStack.length, redo: redoStack.length };
  }

  function clear() {
    undoStack = [];
    redoStack = [];
  }

  return { push, undo, redo, canUndo, canRedo, peekUndo, peekRedo, size, clear };
}
