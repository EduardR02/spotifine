import { afterEach, beforeEach, expect, test } from "bun:test";
import { formatTotal, formatTotalMs } from "./time.js";

globalThis.$state ??= Object.assign((value) => value, { raw: (value) => value });
const {
  api,
  applyPlayback,
  coverUrl,
  isCoverProtocolUrl,
  currentPositionMs,
  playheadEpoch,
  playheadHeartbeat,
} = await import("./state.svelte.js");

let previousWindow;

beforeEach(() => {
  previousWindow = globalThis.window;
  globalThis.window = {
    __TAURI_INTERNALS__: {
      convertFileSrc: (path, protocol) => `http://${protocol}.localhost/${encodeURIComponent(path)}`,
      invoke: () => Promise.resolve(null),
    },
  };
  applyPlayback({ playing: false, buffering: false, duration_ms: 180_000, position_ms: 0 });
});

afterEach(() => {
  applyPlayback({ playing: false });
  if (previousWindow === undefined) delete globalThis.window;
  else globalThis.window = previousWindow;
});

test("coverUrl appends fixed thumbnail buckets only for cover protocol URLs", () => {
  const raw = "https://i.scdn.co/image/abc123";
  expect(coverUrl("")).toBe("");
  expect(coverUrl(raw)).toBe(`http://cover.localhost/${encodeURIComponent(raw)}`);
  expect(coverUrl(raw, 36)).toBe(`http://cover.localhost/${encodeURIComponent(raw)}?w=96`);
  expect(coverUrl(raw, 48)).toBe(`http://cover.localhost/${encodeURIComponent(raw)}?w=96`);
  expect(coverUrl(raw, 49)).toBe(`http://cover.localhost/${encodeURIComponent(raw)}?w=320`);
  expect(coverUrl(raw, 160)).toBe(`http://cover.localhost/${encodeURIComponent(raw)}?w=320`);
  expect(coverUrl(raw, 161)).toBe(`http://cover.localhost/${encodeURIComponent(raw)}`);

  // macOS/Linux custom protocol scheme
  globalThis.window.__TAURI_INTERNALS__.convertFileSrc = (path, protocol) =>
    `${protocol}://localhost/${encodeURIComponent(path)}`;
  expect(coverUrl(raw, 32)).toBe(`cover://localhost/${encodeURIComponent(raw)}?w=96`);
  expect(coverUrl(raw, 148)).toBe(`cover://localhost/${encodeURIComponent(raw)}?w=320`);

  // External harness URLs are left untouched
  globalThis.window.__TAURI_INTERNALS__.convertFileSrc = (path) => path;
  expect(coverUrl(raw, 36)).toBe(raw);
  expect(isCoverProtocolUrl(raw)).toBe(false);
  expect(isCoverProtocolUrl("http://cover.localhost/foo")).toBe(true);
  expect(isCoverProtocolUrl("cover://localhost/foo")).toBe(true);
});

test("formatTotalMs matches formatTotal without intermediate track arrays", () => {
  const tracks = [{ duration_ms: 180_000 }, { duration_ms: 215_000 }, { duration_ms: 0 }];
  expect(formatTotal(tracks)).toBe("6 min 35 sec");
  expect(formatTotalMs(395_000)).toBe("6 min 35 sec");
  expect(formatTotalMs(0)).toBe("0 sec");
  expect(formatTotalMs(3_660_000)).toBe("1 hr 1 min");
});

test("playhead epoch separates structural resyncs from routine position heartbeats", async () => {
  applyPlayback({ playing: true, buffering: false, duration_ms: 180_000, position_ms: 10_000 });
  const epochBefore = playheadEpoch();
  const heartbeatBefore = playheadHeartbeat();
  // Position-only payload during steady playback bumps heartbeat, not epoch.
  applyPlayback({ position_ms: 10_050 });
  expect(playheadHeartbeat()).toBe(heartbeatBefore + 1);
  expect(playheadEpoch()).toBe(epochBefore);
  expect(currentPositionMs()).toBeGreaterThanOrEqual(10_050);

  // Explicit seek bumps epoch to force immediate WAAPI resync.
  await api.seek(45_000);
  expect(playheadEpoch()).toBe(epochBefore + 1);
  expect(currentPositionMs()).toBeGreaterThanOrEqual(45_000);
});
