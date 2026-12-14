/**
 * Pure multi-select state model and multi-row block reorder planners for virtualized track lists.
 * All row checks are O(1) against a Set of stable occurrence row keys.
 */

/** @returns {{ keys: Set<string>, anchorKey: string | null }} */
export function createSelection() {
  return { keys: new Set(), anchorKey: null };
}

export function clearSelection() {
  return { keys: new Set(), anchorKey: null };
}

/**
 * Standard desktop click selection:
 * - plain click: single row (preserves identity when clicking sole selected row for smooth dblclick)
 * - Ctrl/Cmd+click: toggle row and move anchor
 * - Shift+click: contiguous range from anchor (additive when Ctrl/Cmd is also held)
 */
export function selectClick(state, rowKeys, index, { ctrl = false, meta = false, shift = false } = {}) {
  if (!Array.isArray(rowKeys) || index < 0 || index >= rowKeys.length) return state;
  const key = rowKeys[index];
  if (key == null) return state;
  const mod = Boolean(ctrl || meta);

  if (shift) {
    const anchorIdx = state.anchorKey != null ? rowKeys.indexOf(state.anchorKey) : -1;
    const from = anchorIdx >= 0 ? anchorIdx : index;
    const lo = Math.min(from, index);
    const hi = Math.max(from, index);
    const next = mod ? new Set(state.keys) : new Set();
    for (let i = lo; i <= hi; i++) {
      if (rowKeys[i] != null) next.add(rowKeys[i]);
    }
    return {
      keys: next,
      anchorKey: anchorIdx >= 0 ? state.anchorKey : key,
    };
  }

  if (mod) {
    const next = new Set(state.keys);
    if (next.has(key)) next.delete(key);
    else next.add(key);
    return { keys: next, anchorKey: key };
  }

  if (state.keys.size === 1 && state.keys.has(key)) {
    return state.anchorKey === key ? state : { keys: state.keys, anchorKey: key };
  }
  return { keys: new Set([key]), anchorKey: key };
}

/**
 * Standard desktop right-click selection:
 * - right-clicking an already selected row keeps the selection intact (enabling batch menu)
 * - right-clicking an unselected row selects just that row
 */
export function selectContextClick(state, rowKeys, index) {
  if (!Array.isArray(rowKeys) || index < 0 || index >= rowKeys.length) return state;
  const key = rowKeys[index];
  if (key == null) return state;
  if (state.keys.has(key)) return state;
  return { keys: new Set([key]), anchorKey: key };
}

/** Selects every row key in the list (or those matching optional `predicate(index)`). */
export function selectAll(rowKeys, predicate = null) {
  if (!Array.isArray(rowKeys) || rowKeys.length === 0) return clearSelection();
  const next = new Set();
  let first = null;
  for (let i = 0; i < rowKeys.length; i++) {
    const key = rowKeys[i];
    if (key == null) continue;
    if (predicate && !predicate(i)) continue;
    if (first === null) first = key;
    next.add(key);
  }
  return { keys: next, anchorKey: first };
}

/** Prunes keys that no longer exist in `rowKeys`, preserving reference identity when unchanged. */
export function pruneSelection(state, rowKeys) {
  if (state.keys.size === 0 && state.anchorKey === null) return state;
  const present = new Set(rowKeys ?? []);
  let changed = false;
  for (const key of state.keys) {
    if (!present.has(key)) {
      changed = true;
      break;
    }
  }
  const anchorMissing = state.anchorKey !== null && !present.has(state.anchorKey);
  if (!changed && !anchorMissing) return state;

  const next = new Set();
  for (const key of state.keys) {
    if (present.has(key)) next.add(key);
  }
  return {
    keys: next,
    anchorKey: anchorMissing ? null : state.anchorKey,
  };
}

/** O(1) contiguous-run neighbor info for `.selected`, `.sel-above`, `.sel-below`. */
export function selectionNeighbors(keys, rowKeys, index) {
  if (!keys || keys.size === 0 || index < 0 || index >= rowKeys.length) {
    return { selected: false, above: false, below: false };
  }
  const selected = keys.has(rowKeys[index]);
  if (!selected) return { selected: false, above: false, below: false };
  return {
    selected: true,
    above: index > 0 && keys.has(rowKeys[index - 1]),
    below: index + 1 < rowKeys.length && keys.has(rowKeys[index + 1]),
  };
}

/** Returns selected row indices in ascending displayed order. */
export function selectedIndices(keys, rowKeys) {
  if (!keys || keys.size === 0 || !Array.isArray(rowKeys)) return [];
  const out = [];
  for (let i = 0; i < rowKeys.length; i++) {
    if (keys.has(rowKeys[i])) out.push(i);
  }
  return out;
}

/** Normalizes and validates a list of distinct indices into sorted ascending order. */
function normalizeIndices(length, indices) {
  if (!Number.isInteger(length) || length <= 0 || !Array.isArray(indices) || indices.length === 0) {
    return [];
  }
  const seen = new Set();
  const out = [];
  for (const idx of indices) {
    if (Number.isInteger(idx) && idx >= 0 && idx < length && !seen.has(idx)) {
      seen.add(idx);
      out.push(idx);
    }
  }
  out.sort((a, b) => a - b);
  return out;
}

/**
 * Count of non-selected indices strictly before `rawSlot` (`0 <= rawSlot <= length`).
 * This is the landing start index of the moved block in the resulting list.
 */
export function blockDropLineIndex(sortedIndices, rawSlot) {
  let selectedBefore = 0;
  for (let i = 0; i < sortedIndices.length; i++) {
    if (sortedIndices[i] < rawSlot) selectedBefore++;
    else break;
  }
  return Math.max(0, rawSlot - selectedBefore);
}

/**
 * True when moving `sortedIndices` to insertion gap `rawSlot` would leave the list order unchanged.
 * That happens iff the selection is contiguous and its start equals `blockDropLineIndex`.
 */
export function isBlockMoveNoop(sortedIndices, rawSlot) {
  const k = sortedIndices.length;
  if (k === 0) return true;
  const contiguous = sortedIndices[k - 1] - sortedIndices[0] === k - 1;
  if (!contiguous) return false;
  return blockDropLineIndex(sortedIndices, rawSlot) === sortedIndices[0];
}

/**
 * Visual row-count vertical offset for non-selected row `rowIndex` while dragging `sortedIndices`
 * over insertion gap `rawSlot` (`0 <= rawSlot <= length`). Returns `0` for selected or unmoved rows.
 */
export function blockDragOffset(rowIndex, sortedIndices, rawSlot) {
  const k = sortedIndices.length;
  if (k === 0 || rawSlot < 0) return 0;
  let selBefore = 0;
  for (let j = 0; j < k; j++) {
    if (sortedIndices[j] === rowIndex) return 0;
    if (sortedIndices[j] < rowIndex) selBefore++;
    else break;
  }
  return rowIndex < rawSlot ? (selBefore === 0 ? 0 : -selBefore) : k - selBefore;
}

/**
 * Decomposes moving `indices` (contiguous or non-contiguous, preserving their relative order)
 * to pre-move insertion gap `rawSlot` (`0 <= rawSlot <= length`) into minimal sequential
 * single-item `{ from, to }` moves.
 */
export function planBlockReorderMoves(length, indices, rawSlot) {
  const sorted = normalizeIndices(length, indices);
  const k = sorted.length;
  if (k === 0) return [];
  const slot = Math.max(0, Math.min(length, Math.round(rawSlot)));
  if (isBlockMoveNoop(sorted, slot)) return [];

  const left = [];
  const right = [];
  for (let i = 0; i < k; i++) {
    if (sorted[i] < slot) left.push(sorted[i]);
    else right.push(sorted[i]);
  }
  const dest = slot - left.length;
  const moves = [];

  // Items before the drop gap move right (process last-to-first so earlier indices stay valid).
  for (let i = left.length - 1; i >= 0; i--) {
    const from = left[i];
    const to = dest + i;
    if (from !== to) moves.push({ from, to });
  }
  // Items at/after the drop gap move left (process first-to-last so later indices stay valid).
  for (let i = 0; i < right.length; i++) {
    const from = right[i];
    const to = dest + left.length + i;
    if (from !== to) moves.push({ from, to });
  }
  return moves;
}

/**
 * Plans sequential `moveUpcoming(from, to, targetPriority)` calls to move a block of selected
 * rows between Priority ("Next in queue") and Background ("Next from ...") sections while
 * preserving the selected rows' relative order.
 */
export function planCrossUpcomingMoves({
  totalUpcoming,
  priorityCount,
  sourceIndices,
  sourceIsPriority,
  targetSlot,
}) {
  const sectionLen = sourceIsPriority ? priorityCount : Math.max(0, totalUpcoming - priorityCount);
  const sorted = normalizeIndices(sectionLen, sourceIndices);
  if (sorted.length === 0 || totalUpcoming <= 0) return [];

  const steps = [];
  if (sourceIsPriority) {
    // Priority -> Background: insert right-to-left at `bgSlot` so relative order is preserved.
    const bgLen = Math.max(0, totalUpcoming - priorityCount);
    const bgSlot = Math.max(0, Math.min(bgLen, Math.round(targetSlot)));
    let curP = priorityCount;
    for (let i = sorted.length - 1; i >= 0; i--) {
      const from = sorted[i];
      const to = Math.min(totalUpcoming - 1, Math.max(0, curP - 1) + bgSlot);
      steps.push({ from, to, targetPriority: false });
      curP -= 1;
    }
  } else {
    // Background -> Priority: insert left-to-right at `prioSlot + i`; each remaining
    // background item stays at `priorityCount + sorted[i]` in upcoming coordinates.
    const prioSlot = Math.max(0, Math.min(priorityCount, Math.round(targetSlot)));
    for (let i = 0; i < sorted.length; i++) {
      const from = priorityCount + sorted[i];
      const to = Math.min(totalUpcoming - 1, prioSlot + i);
      steps.push({ from, to, targetPriority: true });
    }
  }
  return steps;
}
