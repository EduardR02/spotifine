import { expect, test } from "bun:test";
import { createCanvasLookups, createCanvasOwner, FRAME_WAIT_MS, LOOKUP_WAIT_MS } from "./canvas.js";

const settle = async () => { for (let i = 0; i < 8; i++) await Promise.resolve(); };

function fakeClock() {
  let now = 0;
  let id = 0;
  const jobs = new Map();
  return {
    now: () => now,
    wait: (fn, ms) => (jobs.set(++id, { fn, at: now + ms }), id),
    unwait: (job) => jobs.delete(job),
    advance(ms) {
      now += ms;
      for (const [job, { fn, at }] of [...jobs].sort((a, b) => a[1].at - b[1].at)) {
        if (at > now) break;
        jobs.delete(job);
        fn();
      }
    },
    get pending() { return jobs.size; },
  };
}

function panel() {
  const requests = [];
  const lookups = createCanvasLookups((id) => new Promise((resolve, reject) => requests.push({ id, resolve, reject })));
  const decoded = new Set();
  const clock = fakeClock();
  const changes = [];
  const owner = createCanvasOwner({
    lookups,
    decoded: (url) => decoded.has(url),
    changed: (picture) => changes.push(picture),
    clock,
  });
  return {
    owner, lookups, requests, decoded, clock, changes,
    get picture() { return changes.at(-1); },
    get mark() { return changes.length; },
    hazeSince(from) {
      const out = [];
      for (const { haze } of changes.slice(from)) if (out.at(-1) !== haze) out.push(haze);
      return out;
    },
    shownSince(from) {
      const out = [];
      let last = from > 0 ? changes[from - 1].shown : null;
      for (const { shown } of changes.slice(from)) {
        if (shown === last) continue;
        last = shown;
        out.push(shown.loop ? `loop:${shown.loop}` : `cover:${shown.cover}`);
      }
      return out;
    },
    play: (key, ahead = "", { enabled = true, visible = true, cover = key || null } = {}) =>
      owner.update({ key, cover, enabled, visible, ahead }),
  };
}

async function showing(key, loop) {
  const p = panel();
  p.play(key);
  p.requests[0].resolve(loop ? { url: loop } : null);
  await settle();
  if (loop) p.owner.arrive(loop);
  return p;
}

test("known none and known decoded Canvas settle immediately without holding", async () => {
  const p = await showing("a", "loop-a");
  p.play("b");
  p.requests[1].resolve(null);
  await settle();
  p.decoded.add("loop-a");

  let mark = p.mark;
  p.play("a");
  expect(p.picture).toMatchObject({ url: "loop-a", ready: true, haze: "video" });
  expect(p.shownSince(mark)).toEqual(["loop:loop-a"]);
  expect(p.hazeSince(mark)).toEqual(["video"]);

  mark = p.mark;
  p.play("b");
  expect(p.picture).toMatchObject({ url: "", haze: "cover" });
  expect(p.shownSince(mark)).toEqual(["cover:b"]);
  expect(p.clock.pending).toBe(0);
});

test("unknown records hold the previous picture and haze across lookup and first-frame bounds", async () => {
  const p = await showing("a", "loop-a");
  const mark = p.mark;
  p.play("b");
  expect(p.picture).toMatchObject({ url: "", haze: "hold", shown: { loop: "loop-a", cover: "a" } });
  p.clock.advance(LOOKUP_WAIT_MS - 100);
  p.requests[1].resolve({ url: "loop-b" });
  await settle();
  expect(p.picture).toMatchObject({ url: "loop-b", ready: false, haze: "hold", shown: { loop: "loop-a", cover: "a" } });
  p.clock.advance(FRAME_WAIT_MS - LOOKUP_WAIT_MS + 99);
  expect(p.picture.haze).toBe("hold");
  p.owner.arrive("loop-b");
  expect(p.picture).toMatchObject({ url: "loop-b", ready: true, haze: "video", shown: { loop: "loop-b", cover: "b", swap: true } });
  expect(p.shownSince(mark)).toEqual(["loop:loop-b"]);
  expect(p.hazeSince(mark)).toEqual(["hold", "video"]);
  expect(p.clock.pending).toBe(0);
});

test("lookup or frame timeout falls back to cover once, and a late Canvas only reaches the panel", async () => {
  let p = await showing("a", "loop-a");
  let mark = p.mark;
  p.play("b");
  p.clock.advance(LOOKUP_WAIT_MS);
  expect(p.picture).toMatchObject({ haze: "cover", shown: { loop: "", cover: "b" } });
  p.requests[1].resolve({ url: "loop-b" });
  await settle();
  p.owner.arrive("loop-b");
  expect(p.picture).toMatchObject({ url: "loop-b", ready: true, haze: "cover", shown: { loop: "loop-b", cover: "b" } });
  expect(p.hazeSince(mark)).toEqual(["hold", "cover"]);

  p = await showing("a", "loop-a");
  mark = p.mark;
  p.play("b");
  p.requests[1].resolve({ url: "loop-b" });
  await settle();
  p.clock.advance(FRAME_WAIT_MS);
  expect(p.picture).toMatchObject({ haze: "cover", shown: { loop: "", cover: "b" } });
  p.owner.arrive("loop-b");
  expect(p.picture).toMatchObject({ ready: true, haze: "cover", shown: { loop: "loop-b", cover: "b" } });
});

test("rapid skips hold once and only accept the final record's Canvas", async () => {
  const p = await showing("a", "loop-a");
  const mark = p.mark;
  for (const key of ["b", "c", "d"]) {
    p.play(key);
    p.clock.advance(150);
  }
  for (const r of p.requests.slice(1, 3)) r.resolve({ url: `loop-${r.id}` });
  await settle();
  p.owner.arrive("loop-b");
  p.owner.arrive("loop-c");
  expect(p.picture).toMatchObject({ url: "", haze: "hold", shown: { loop: "loop-a", cover: "a" } });
  expect(p.lookups.peek("b")).toBe("loop-b");
  p.requests[3].resolve({ url: "loop-d" });
  await settle();
  p.owner.arrive("loop-d");
  expect(p.shownSince(mark)).toEqual(["loop:loop-d"]);
  expect(p.hazeSince(mark)).toEqual(["hold", "video"]);
});

test("failed lookup falls back to cover and retries on next visit; failed loop drops to cover", async () => {
  const p = await showing("a", "loop-a");
  p.play("b");
  p.owner.fail("loop-a");
  expect(p.picture).toMatchObject({ haze: "hold", shown: { loop: "", cover: "a" } });
  p.requests[1].reject(new Error("offline"));
  await settle();
  expect(p.picture).toMatchObject({ url: "", haze: "cover", shown: { loop: "", cover: "b" } });
  p.play("c");
  p.play("b");
  expect(p.requests.map((r) => r.id)).toEqual(["a", "b", "c", "b"]);
  p.requests[3].resolve({ url: "loop-b" });
  await settle();
  p.owner.fail("loop-b");
  expect(p.picture).toMatchObject({ url: "", haze: "cover", shown: { loop: "", cover: "b", swap: false } });
});

test("preload warming advances straight to video and drops obsolete preloads", async () => {
  const p = await showing("a", "loop-a");
  p.play("a", "b");
  p.requests[1].resolve({ url: "loop-b" });
  await settle();
  expect(p.picture.warm).toBe("loop-b");
  p.decoded.add("loop-b");
  const mark = p.mark;
  p.play("b", "");
  expect(p.picture).toMatchObject({ url: "loop-b", ready: true, haze: "video", warm: "" });
  expect(p.shownSince(mark)).toEqual(["loop:loop-b"]);
  expect(p.hazeSince(mark)).toEqual(["video"]);

  p.play("b", "b");
  expect(p.picture.warm).toBe("");
  p.play("", "c");
  expect(p.picture).toMatchObject({ url: "", haze: "cover" });
  p.requests[2].resolve({ url: "loop-c" });
  await settle();
  expect(p.picture.warm).toBe("loop-c");
  p.play("x", "");
  expect(p.picture.warm).toBe("");
});

test("Canvas off, swap toggle, visibility pause, and disposal behave cleanly", async () => {
  const p = await showing("a", "loop-a");
  p.owner.swap();
  expect(p.picture.shown).toMatchObject({ loop: "", cover: "a", swap: true });
  p.owner.swap();
  expect(p.picture.shown.loop).toBe("loop-a");

  p.play("a", "b", { enabled: false });
  expect(p.picture).toMatchObject({ url: "", haze: "cover", warm: "", shown: { loop: "", cover: "a" } });
  p.play("b", "", { visible: false });
  expect(p.clock.pending).toBe(0);
  expect(p.picture.shown.cover).toBe("a");
  p.play("b");
  p.requests[1].resolve(null);
  await settle();
  expect(p.picture.shown.cover).toBe("b");

  const count = p.changes.length;
  p.owner.dispose();
  p.play("c");
  expect(p.changes).toHaveLength(count);
});

test("lookups are deduplicated, bounded, and cleared on forget", async () => {
  let calls = 0;
  let answer;
  const lookups = createCanvasLookups(() => (calls++, new Promise((resolve) => { answer = resolve; })), 2);
  const first = lookups.lookup("a");
  const second = lookups.lookup("a");
  expect(calls).toBe(1);
  answer({ url: "loop-a" });
  expect(await Promise.all([first, second])).toEqual(["loop-a", "loop-a"]);
  expect(lookups.peek("a")).toBe("loop-a");
  lookups.forget();
  expect(lookups.peek("a")).toBeUndefined();
});

test("cold-start preview holds Canvas until auth is ready and ignores equal cover object churn", async () => {
  const p = panel();
  const coverA = { src: "cover://a", id: "alb-a", name: "Album A" };
  p.owner.update({ key: "a", cover: coverA, enabled: true, visible: true, ahead: "b", ready: false });
  expect(p.requests).toHaveLength(0);
  expect(p.picture.haze).toBe("hold");
  expect(p.picture.shown).toEqual({ loop: "", cover: null, swap: false });

  p.clock.advance(250);
  p.owner.update({ key: "a", cover: { ...coverA }, enabled: true, visible: true, ahead: "b", ready: true });
  expect(p.requests.map((r) => r.id)).toEqual(["a", "b"]);
  p.requests[0].resolve({ url: "loop-a" });
  await settle();
  p.owner.arrive("loop-a");
  const settledShown = p.picture.shown;
  expect(settledShown).toMatchObject({ loop: "loop-a", swap: true });
  expect(p.picture.haze).toBe("video");

  // Replacing queue with an equal cover object does not churn `shown`.
  p.owner.update({ key: "a", cover: { ...coverA }, enabled: true, visible: true, ahead: "b", ready: true });
  expect(p.picture.shown).toBe(settledShown);
});

test("hiding and restoring panel after video unload (e.g. toggling Lyrics) avoids undecoded black frame and stale previous loop", async () => {
  const p = await showing("a", "loop-a");
  expect(p.picture.shown).toMatchObject({ loop: "loop-a", cover: "a", swap: true });

  // Toggle Lyrics on (visible: false) — NowPlayingPanel unmounts <video> so decoded("loop-a") is false.
  p.play("a", "", { visible: false });
  // Toggle Lyrics off (visible: true) on the same track — drops to cover until remounted <video> arrives.
  p.play("a", "", { visible: true });
  expect(p.picture).toMatchObject({ url: "loop-a", ready: false, haze: "hold", shown: { loop: "", cover: "a", swap: false } });
  p.owner.arrive("loop-a");
  expect(p.picture).toMatchObject({ url: "loop-a", ready: true, haze: "video", shown: { loop: "loop-a", cover: "a", swap: true } });

  // Toggle Lyrics on, skip to Track B while in Lyrics, then exit Lyrics — never remounts Track A's loop.
  p.play("a", "", { visible: false });
  p.play("b", "", { visible: false });
  p.play("b", "", { visible: true });
  expect(p.picture.shown).toEqual({ loop: "", cover: "b", swap: false });
});
