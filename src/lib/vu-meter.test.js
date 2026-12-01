import { expect, spyOn, test } from "bun:test";
import { createMeterTicker, setMeterActivity, vuMeter } from "./vu-meter.js";
import { settle } from "./test-tauri-mock.js";

function clock() {
  let now = 0, id = 0;
  const jobs = new Map();
  return {
    now: () => now,
    repeat: (fn) => (jobs.set(++id, fn), id),
    cancel: (job) => jobs.delete(job),
    advance(ms) { now += ms; for (const fn of jobs.values()) fn(); },
    get pending() { return jobs.size; },
  };
}

function meter() {
  let drawn = null;
  return { draw: (values) => (drawn = [...values]), picture: () => drawn };
}

function withRealTimers(run) {
  let now = 0, id = 0;
  const jobs = new Map();
  const currentTime = spyOn(performance, "now").mockImplementation(() => now);
  const schedule = spyOn(globalThis, "setTimeout").mockImplementation((fn, delay) => {
    jobs.set(++id, { fn, delay, at: now + delay });
    return id;
  });
  const cancel = spyOn(globalThis, "clearTimeout").mockImplementation((job) => jobs.delete(job));
  const ticker = createMeterTicker();
  try {
    run({ ticker, jobs, get now() { return now; }, set now(v) { now = v; } });
  } finally {
    ticker.running(false);
    cancel.mockRestore();
    schedule.mockRestore();
    currentTime.mockRestore();
  }
}

test("hidden meters do no work and all visible meters share one clock", () => {
  const time = clock(), ticker = createMeterTicker(time);
  const a = meter(), b = meter();
  const first = ticker.add(a.draw), second = ticker.add(b.draw);
  ticker.running(true);
  time.advance(200);
  expect(time.pending).toBe(0);
  expect(a.picture()).toBe(null);
  ticker.visible(first, true);
  ticker.visible(second, true);
  expect(time.pending).toBe(1);
  expect(a.picture()).toEqual(b.picture());
  const hidden = a.picture();
  ticker.visible(first, false);
  time.advance(300);
  expect(a.picture()).toEqual(hidden);
  expect(b.picture()).not.toEqual(hidden);
  ticker.visible(second, false);
  expect(time.pending).toBe(0);
});

test("pause freezes the picture and resume continues without replaying hidden time", () => {
  const time = clock(), ticker = createMeterTicker(time);
  const a = meter(), first = ticker.add(a.draw);
  ticker.visible(first, true);
  expect(time.pending).toBe(0);
  ticker.running(true);
  time.advance(200);
  ticker.running(false);
  const paused = a.picture();
  time.advance(5000);
  expect(time.pending).toBe(0);
  expect(a.picture()).toEqual(paused);
  ticker.running(true);
  expect(a.picture()).toEqual(paused);
  time.advance(300);
  expect(a.picture()).not.toEqual(paused);
  ticker.running(false);
  expect(time.pending).toBe(0);
});

test("removing the last visible meter cancels work and a later mount may animate", () => {
  const time = clock(), ticker = createMeterTicker(time);
  const a = meter(), b = meter();
  const first = ticker.add(a.draw);
  ticker.running(true);
  ticker.visible(first, true);
  ticker.remove(first);
  const removed = a.picture();
  time.advance(2000);
  expect(time.pending).toBe(0);
  expect(a.picture()).toEqual(removed);
  const second = ticker.add(b.draw);
  ticker.visible(second, true);
  expect(time.pending).toBe(1);
  const mounted = b.picture();
  time.advance(200);
  expect(b.picture()).not.toEqual(mounted);
  expect(a.picture()).toEqual(removed);
  ticker.remove(second);
  expect(time.pending).toBe(0);
});

test("a delayed real clock skips catch-up work and cancellation cannot restart it", () => {
  withRealTimers((env) => {
    const a = meter(), b = meter();
    const first = env.ticker.add(a.draw), second = env.ticker.add(b.draw);
    env.ticker.running(true);
    env.ticker.visible(first, true);
    env.ticker.visible(second, true);
    const initial = a.picture();
    expect(env.jobs.size).toBe(1);
    const late = env.jobs.values().next().value;
    env.jobs.clear();
    env.now = 1000;
    late.fn();
    expect(env.jobs.size).toBe(1);
    expect(a.picture()).not.toEqual(initial);
    expect(a.picture()).toEqual(b.picture());
    const pending = env.jobs.values().next().value;
    expect(pending.delay).toBeGreaterThan(0);

    env.ticker.running(false);
    const paused = a.picture();
    expect(env.jobs.size).toBe(0);
    env.now += 5000;
    pending.fn();
    expect(env.jobs.size).toBe(0);
    expect(a.picture()).toEqual(paused);
    expect(b.picture()).toEqual(paused);

    env.ticker.running(true);
    expect(env.jobs.size).toBe(1);
    expect(a.picture()).toEqual(paused);
    const resumed = env.jobs.values().next().value;
    env.jobs.clear();
    env.now += resumed.delay;
    resumed.fn();
    expect(a.picture()).not.toEqual(paused);
    expect(a.picture()).toEqual(b.picture());
    env.ticker.remove(first);
    expect(env.jobs.size).toBe(1);
    env.ticker.remove(second);
    expect(env.jobs.size).toBe(0);
  });
});

test("the real scheduler bounds nominal cadence to 60 ticks per second without catch-up", () => {
  withRealTimers((env) => {
    const entry = env.ticker.add(() => {});
    let ticks = 0;
    try {
      env.ticker.running(true);
      env.ticker.visible(entry, true);
      while (env.jobs.size) {
        const [job, scheduled] = env.jobs.entries().next().value;
        if (scheduled.at > 1000) break;
        env.jobs.delete(job);
        env.now = scheduled.at;
        scheduled.fn();
        ticks++;
        expect(env.jobs.size).toBe(1);
      }
      expect(ticks).toBeGreaterThanOrEqual(59);
      expect(ticks).toBeLessThanOrEqual(60);
      env.ticker.visible(entry, false);
      expect(env.jobs.size).toBe(0);
    } finally {
      env.ticker.remove(entry);
    }
  });
});

const deferred = () => {
  let resolve, reject;
  const promise = new Promise((yes, no) => { resolve = yes; reject = no; });
  return { promise, resolve, reject };
};

let spriteTestColor = 0;
async function withMeterEnvironment(run) {
  const keys = ["window", "Image", "createImageBitmap", "getComputedStyle", "IntersectionObserver"];
  const previous = new Map(keys.map((key) => [key, Object.getOwnPropertyDescriptor(globalThis, key)]));
  const decodes = [], bitmaps = [], mounted = new Set(), media = new Map();
  const color = `rgb(1, 2, ${++spriteTestColor})`;
  const replacements = {
    window: {
      devicePixelRatio: 1,
      matchMedia(query) {
        const listeners = new Set();
        const result = { matches: false, listeners, addEventListener: (_, fn) => listeners.add(fn), removeEventListener: (_, fn) => listeners.delete(fn) };
        media.set(query, result);
        return result;
      },
    },
    Image: class { decode() { const d = deferred(); decodes.push(d); return d.promise; } },
    createImageBitmap: () => { const d = deferred(); bitmaps.push(d); return d.promise; },
    getComputedStyle: () => ({ color }),
    IntersectionObserver: class { observe() {} unobserve() {} disconnect() {} },
  };
  for (const key of keys) Object.defineProperty(globalThis, key, { configurable: true, writable: true, value: replacements[key] });
  const env = {
    decodes, bitmaps,
    mount() {
      const calls = [], transforms = [];
      const ctx = { setTransform: (...a) => transforms.push(a), clearRect() {}, drawImage: (...a) => calls.push(a) };
      const canvas = { width: 0, height: 0, getContext: () => ctx };
      const action = vuMeter({ transferControlToOffscreen: () => canvas });
      const m = { calls, transforms, canvas, destroy() { if (mounted.delete(m)) action.destroy(); } };
      mounted.add(m);
      return m;
    },
    density(dpr) {
      const old = media.get(`(resolution: ${window.devicePixelRatio}dppx)`);
      window.devicePixelRatio = dpr;
      for (const listener of [...old.listeners]) listener();
    },
  };
  try {
    setMeterActivity(false);
    await run(env);
  } finally {
    for (const m of mounted) m.destroy();
    setMeterActivity(false);
    for (const [key, desc] of previous) {
      if (desc) Object.defineProperty(globalThis, key, desc);
      else delete globalThis[key];
    }
  }
}

for (const stage of ["decode", "bitmap"]) {
  test(`a failed meter ${stage} is handled and a same-colour remount retries`, async () => {
    await withMeterEnvironment(async ({ mount, decodes, bitmaps }) => {
      const first = mount(), shared = mount();
      await settle();
      expect(decodes.length).toBe(1);
      if (stage === "decode") decodes[0].reject(new Error("decode unavailable"));
      else {
        decodes[0].resolve();
        await settle();
        expect(bitmaps.length).toBe(1);
        bitmaps[0].reject(new Error("bitmap unavailable"));
      }
      await settle();
      expect(first.calls).toEqual([]);
      expect(shared.calls).toEqual([]);
      shared.destroy();

      const retry = mount();
      await settle();
      expect(decodes.length).toBe(2);
      decodes[1].resolve();
      await settle();
      const bitmap = { close: () => { throw new Error("shared sprite must stay open"); } };
      bitmaps.at(-1).resolve(bitmap);
      await settle();
      expect(retry.calls.length).toBe(4);
      expect(retry.calls.every(([sprite]) => sprite === bitmap)).toBe(true);
      expect(first.calls).toEqual([]);
      expect(shared.calls).toEqual([]);
    });
  });
}

test("destroyed meters ignore late sprite completion without closing another mount's shared bitmap", async () => {
  await withMeterEnvironment(async ({ mount, decodes, bitmaps }) => {
    const removed = mount(), alive = mount();
    await settle();
    removed.destroy();
    decodes[0].resolve();
    await settle();
    let closed = 0;
    const bitmap = { close: () => closed++ };
    bitmaps[0].resolve(bitmap);
    await settle();
    expect(removed.calls).toEqual([]);
    expect(alive.calls.length).toBe(4);
    expect(closed).toBe(0);
    alive.destroy();
    const remount = mount();
    expect(remount.calls.length).toBe(4);
    expect(remount.calls.every(([sprite]) => sprite === bitmap)).toBe(true);
    expect(decodes.length).toBe(1);
    expect(closed).toBe(0);
  });
});

test("a stale density sprite cannot draw into a refitted or destroyed meter", async () => {
  await withMeterEnvironment(async ({ mount, decodes, bitmaps, density }) => {
    const m = mount();
    await settle();
    density(2);
    await settle();
    expect(decodes.length).toBe(2);
    expect([m.canvas.width, m.canvas.height]).toEqual([28, 26]);
    expect(m.transforms.at(-1)).toEqual([2, 0, 0, 2, 0, 0]);

    decodes[0].resolve();
    await settle();
    bitmaps[0].resolve({});
    await settle();
    expect(m.calls).toEqual([]);
    decodes[1].resolve();
    await settle();
    const currentBitmap = {};
    bitmaps[1].resolve(currentBitmap);
    await settle();
    expect(m.calls.map(([sprite, x, , width]) => [sprite, x, width])).toEqual([
      [currentBitmap, 0, 2], [currentBitmap, 4, 2],
      [currentBitmap, 8, 2], [currentBitmap, 12, 2],
    ]);

    density(3);
    await settle();
    decodes[2].resolve();
    await settle();
    m.destroy();
    bitmaps[2].resolve({});
    await settle();
    expect(m.calls.length).toBe(4);
  });
});

test("a decode rejection after the last meter is destroyed still permits a later mount", async () => {
  await withMeterEnvironment(async ({ mount, decodes, bitmaps }) => {
    const removed = mount();
    await settle();
    removed.destroy();
    decodes[0].reject(new Error("late decode failure"));
    await settle();
    expect(removed.calls).toEqual([]);
    expect(bitmaps.length).toBe(0);

    const retry = mount();
    await settle();
    expect(decodes.length).toBe(2);
    decodes[1].resolve();
    await settle();
    bitmaps[0].resolve({});
    await settle();
    expect(retry.calls.length).toBe(4);
    expect(removed.calls).toEqual([]);
  });
});
