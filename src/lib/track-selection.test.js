import { expect, test } from "bun:test";
import {
  createSelection,
  clearSelection,
  selectClick,
  selectContextClick,
  selectAll,
  pruneSelection,
  selectionNeighbors,
  selectedIndices,
  blockDropLineIndex,
  isBlockMoveNoop,
  blockDragOffset,
  planBlockReorderMoves,
  planCrossUpcomingMoves,
} from "./track-selection.js";
import { movePlaylistItem } from "./playlist-reorder.js";

const KEYS = ["k0", "k1", "k2", "k3", "k4", "k5"];

function applyMoves(items, moves) {
  const out = items.slice();
  for (const { from, to } of moves) movePlaylistItem(out, from, to);
  return out;
}

function simulateCrossUpcoming(priority, background, steps) {
  const p = priority.slice();
  const b = background.slice();
  for (const { from, to, targetPriority } of steps) {
    const pCount = p.length;
    const upcoming = [...p, ...b];
    const item = upcoming[from];
    if (from < pCount && !targetPriority) {
      p.splice(from, 1);
      const bgSlot = Math.max(0, to - Math.max(0, pCount - 1));
      b.splice(Math.min(b.length, bgSlot), 0, item);
    } else if (from >= pCount && targetPriority) {
      b.splice(from - pCount, 1);
      if (to < pCount) p.splice(to, 0, item);
      else p.push(item);
    }
  }
  return { priority: p, background: b };
}

test("plain click selects a single row and stays referentially stable for double-click", () => {
  let sel = createSelection();
  sel = selectClick(sel, KEYS, 2);
  expect([...sel.keys]).toEqual(["k2"]);
  expect(sel.anchorKey).toBe("k2");

  // Re-clicking the sole selected row keeps the exact same selection object (no dblclick flicker).
  const again = selectClick(sel, KEYS, 2);
  expect(again).toBe(sel);

  // Clicking a different row replaces the selection.
  sel = selectClick(sel, KEYS, 4);
  expect([...sel.keys]).toEqual(["k4"]);
  expect(sel.anchorKey).toBe("k4");
});

test("Ctrl/Cmd click toggles individual rows and updates anchor", () => {
  let sel = selectClick(createSelection(), KEYS, 1);
  sel = selectClick(sel, KEYS, 3, { ctrl: true });
  expect([...sel.keys]).toEqual(["k1", "k3"]);
  expect(sel.anchorKey).toBe("k3");

  sel = selectClick(sel, KEYS, 5, { meta: true });
  expect([...sel.keys]).toEqual(["k1", "k3", "k5"]);
  expect(sel.anchorKey).toBe("k5");

  sel = selectClick(sel, KEYS, 3, { ctrl: true });
  expect([...sel.keys]).toEqual(["k1", "k5"]);
  expect(sel.anchorKey).toBe("k3");
});

test("Shift click selects contiguous range and Shift+Ctrl extends additively", () => {
  let sel = selectClick(createSelection(), KEYS, 1);
  sel = selectClick(sel, KEYS, 4, { shift: true });
  expect([...sel.keys]).toEqual(["k1", "k2", "k3", "k4"]);
  // Anchor remains stationary on Shift+Click so subsequent Shift+Clicks adjust from it.
  expect(sel.anchorKey).toBe("k1");

  sel = selectClick(sel, KEYS, 2, { shift: true });
  expect([...sel.keys]).toEqual(["k1", "k2"]);
  expect(sel.anchorKey).toBe("k1");

  // Ctrl+Click moves anchor to 4, then Shift+Ctrl+Click adds 4..5 while keeping 1..2.
  sel = selectClick(sel, KEYS, 4, { ctrl: true });
  sel = selectClick(sel, KEYS, 5, { shift: true, ctrl: true });
  expect(selectedIndices(sel.keys, KEYS)).toEqual([1, 2, 4, 5]);
});

test("Shift click without prior anchor selects the clicked row as anchor", () => {
  const sel = selectClick(createSelection(), KEYS, 3, { shift: true });
  expect([...sel.keys]).toEqual(["k3"]);
  expect(sel.anchorKey).toBe("k3");
});

test("right-click keeps multi-selection when clicking inside it, or selects clicked row outside", () => {
  let sel = selectClick(createSelection(), KEYS, 1);
  sel = selectClick(sel, KEYS, 3, { shift: true });
  const kept = selectContextClick(sel, KEYS, 2);
  expect(kept).toBe(sel);
  expect(selectedIndices(kept.keys, KEYS)).toEqual([1, 2, 3]);

  const replaced = selectContextClick(sel, KEYS, 5);
  expect([...replaced.keys]).toEqual(["k5"]);
  expect(replaced.anchorKey).toBe("k5");
});

test("selectAll, clearSelection, and pruneSelection handle removals cleanly", () => {
  let sel = selectAll(KEYS);
  expect(sel.keys.size).toBe(KEYS.length);
  expect(sel.anchorKey).toBe("k0");

  // Unchanged list preserves reference identity.
  expect(pruneSelection(sel, KEYS)).toBe(sel);

  // Removing rows prunes only missing keys and resets anchor if anchor disappeared.
  const narrowed = pruneSelection(sel, ["k1", "k3", "k5"]);
  expect([...narrowed.keys]).toEqual(["k1", "k3", "k5"]);
  expect(narrowed.anchorKey).toBe(null);

  const cleared = clearSelection();
  expect(cleared.keys.size).toBe(0);
  expect(cleared.anchorKey).toBe(null);
});

test("selectionNeighbors reports O(1) contiguous run boundaries", () => {
  const keys = new Set(["k1", "k2", "k3", "k5"]);
  expect(selectionNeighbors(keys, KEYS, 0)).toEqual({ selected: false, above: false, below: false });
  expect(selectionNeighbors(keys, KEYS, 1)).toEqual({ selected: true, above: false, below: true });
  expect(selectionNeighbors(keys, KEYS, 2)).toEqual({ selected: true, above: true, below: true });
  expect(selectionNeighbors(keys, KEYS, 3)).toEqual({ selected: true, above: true, below: false });
  expect(selectionNeighbors(keys, KEYS, 4)).toEqual({ selected: false, above: false, below: false });
  expect(selectionNeighbors(keys, KEYS, 5)).toEqual({ selected: true, above: false, below: false });
});

test("planBlockReorderMoves handles contiguous and non-contiguous block moves to any slot", () => {
  const base = ["a", "b", "c", "d", "e", "f"];

  // Non-contiguous [1, 3] ("b", "d") to top (slot 0)
  expect(applyMoves(base, planBlockReorderMoves(6, [1, 3], 0))).toEqual(["b", "d", "a", "c", "e", "f"]);

  // Non-contiguous [0, 2] ("a", "c") to slot 4 (between d and e)
  expect(applyMoves(base, planBlockReorderMoves(6, [0, 2], 4))).toEqual(["b", "d", "a", "c", "e", "f"]);

  // Non-contiguous [1, 3, 4] ("b", "d", "e") to slot 2 (gathers around slot 2)
  expect(applyMoves(base, planBlockReorderMoves(6, [1, 3, 4], 2))).toEqual(["a", "b", "d", "e", "c", "f"]);

  // Contiguous [1, 2] ("b", "c") to bottom (slot 6)
  expect(applyMoves(base, planBlockReorderMoves(6, [1, 2], 6))).toEqual(["a", "d", "e", "f", "b", "c"]);

  // Contiguous [2, 3] ("c", "d") to top (slot 0)
  expect(applyMoves(base, planBlockReorderMoves(6, [2, 3], 0))).toEqual(["c", "d", "a", "b", "e", "f"]);

  // Contiguous [2, 3] dropped inside its own range [2, 3, 4] is a no-op.
  expect(isBlockMoveNoop([2, 3], 2)).toBe(true);
  expect(isBlockMoveNoop([2, 3], 3)).toBe(true);
  expect(isBlockMoveNoop([2, 3], 4)).toBe(true);
  expect(planBlockReorderMoves(6, [2, 3], 3)).toEqual([]);

  // Non-contiguous [1, 3] dropped at slot 2 is NOT a no-op (gathers b & d together).
  expect(isBlockMoveNoop([1, 3], 2)).toBe(false);
  expect(applyMoves(base, planBlockReorderMoves(6, [1, 3], 2))).toEqual(["a", "b", "d", "c", "e", "f"]);
});

test("blockDragOffset and blockDropLineIndex match exact final positions during drag", () => {
  // Base [0, 1*, 2, 3*, 4], dragging [1, 3] to slot 2 -> final [0, 1*, 3*, 2, 4]
  expect(blockDropLineIndex([1, 3], 2)).toBe(1);
  expect(blockDragOffset(0, [1, 3], 2)).toBe(0);  // stays at 0
  expect(blockDragOffset(1, [1, 3], 2)).toBe(0);  // dragged source
  expect(blockDragOffset(2, [1, 3], 2)).toBe(1);  // shifts 2 -> 3
  expect(blockDragOffset(3, [1, 3], 2)).toBe(0);  // dragged source
  expect(blockDragOffset(4, [1, 3], 2)).toBe(0);  // stays at 4

  // Dragging [1, 3] to bottom (slot 5) -> final [0, 2, 4, 1*, 3*]
  expect(blockDropLineIndex([1, 3], 5)).toBe(3);
  expect(blockDragOffset(0, [1, 3], 5)).toBe(0);  // stays at 0
  expect(blockDragOffset(2, [1, 3], 5)).toBe(-1); // shifts 2 -> 1
  expect(blockDragOffset(4, [1, 3], 5)).toBe(-2); // shifts 4 -> 2
});

test("planCrossUpcomingMoves moves blocks cleanly between Priority and Background", () => {
  // Priority -> Background middle
  const p2b = planCrossUpcomingMoves({
    totalUpcoming: 5,
    priorityCount: 3,
    sourceIndices: [0, 2],
    sourceIsPriority: true,
    targetSlot: 1,
  });
  expect(simulateCrossUpcoming(["P0", "P1", "P2"], ["B0", "B1"], p2b)).toEqual({
    priority: ["P1"],
    background: ["B0", "P0", "P2", "B1"],
  });

  // Priority -> Background end
  const p2bEnd = planCrossUpcomingMoves({
    totalUpcoming: 5,
    priorityCount: 3,
    sourceIndices: [0, 2],
    sourceIsPriority: true,
    targetSlot: 2,
  });
  expect(simulateCrossUpcoming(["P0", "P1", "P2"], ["B0", "B1"], p2bEnd)).toEqual({
    priority: ["P1"],
    background: ["B0", "B1", "P0", "P2"],
  });

  // Background -> Priority middle
  const b2p = planCrossUpcomingMoves({
    totalUpcoming: 6,
    priorityCount: 2,
    sourceIndices: [0, 2],
    sourceIsPriority: false,
    targetSlot: 1,
  });
  expect(simulateCrossUpcoming(["P0", "P1"], ["B0", "B1", "B2", "B3"], b2p)).toEqual({
    priority: ["P0", "B0", "B2", "P1"],
    background: ["B1", "B3"],
  });

  // Background -> Priority end (moving all background rows)
  const b2pAll = planCrossUpcomingMoves({
    totalUpcoming: 4,
    priorityCount: 2,
    sourceIndices: [0, 1],
    sourceIsPriority: false,
    targetSlot: 2,
  });
  expect(simulateCrossUpcoming(["P0", "P1"], ["B0", "B1"], b2pAll)).toEqual({
    priority: ["P0", "P1", "B0", "B1"],
    background: [],
  });
});
