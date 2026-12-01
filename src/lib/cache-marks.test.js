import { expect, test } from "bun:test";

globalThis.$state = Object.assign((v) => v, { raw: (v) => v });
globalThis.$derived = Object.assign((v) => v, { by: (fn) => fn() });
const { applyPlayback, isCached, clearCache, api, playback } = await import("./state.svelte.js");

const track = (id, cached = false) => ({ id, uri: `spotify:track:${id}`, name: id, cached });

test("central cache-mark store tracks downloads, evictions, resets, and precedence in O(1)", async () => {
  const rowA = track("cm-a", true);
  const rowB = track("cm-b", false);
  expect(isCached(rowA)).toBe(true);
  expect(isCached(rowB)).toBe(false);

  const queue = [rowA, rowB];
  applyPlayback({ queue, queue_revision: 9101, cached_ids: ["cm-b"] });
  expect(playback.queue).toBe(queue);
  expect(isCached(rowB)).toBe(true);
  expect(isCached({ id: "cm-b", cached: false })).toBe(true);

  // Negative mark overrides even a track object carrying cached: true.
  applyPlayback({ queue_revision: 9101, uncached_ids: ["cm-a"] });
  expect(isCached(rowA)).toBe(false);
  expect(isCached(rowB)).toBe(true);

  // Precedence within one payload: reset -> uncached -> cached.
  applyPlayback({
    queue_revision: 9101,
    cache_marks_reset: true,
    uncached_ids: ["cm-c"],
    cached_ids: ["cm-c"],
  });
  expect(isCached(rowA)).toBe(false);
  expect(isCached(rowB)).toBe(false);
  expect(isCached({ id: "cm-c", cached: false })).toBe(true);

  // Successful audio clear resets all marks; cover clear leaves audio marks intact.
  const origClear = api.clearCache;
  try {
    api.clearCache = async () => ({ audio: { entries: 0, bytes: 0 }, covers: { entries: 0, bytes: 0 } });
    await clearCache("covers");
    expect(isCached({ id: "cm-c" })).toBe(true);
    await clearCache("audio");
    expect(isCached({ id: "cm-c" })).toBe(false);
    expect(isCached(track("cm-old", true))).toBe(false);
  } finally {
    api.clearCache = origClear;
  }
});
