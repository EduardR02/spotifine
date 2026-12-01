import { expect, spyOn, test } from "bun:test";
import { createLruCache, createSerialQueue } from "./cache.js";

test("createLruCache bounds size, enforces TTL, deduplicates in-flight loads, and fences clear()", async () => {
  let now = 1_000;
  const clock = spyOn(Date, "now").mockImplementation(() => now);
  try {
    const cache = createLruCache({ max: 2, maxAgeMs: 100 });
    cache.set("a", 1);
    cache.set("b", 2);
    expect(cache.get("a")).toBe(1);
    cache.set("c", 3);
    expect([cache.get("b"), cache.get("a"), cache.get("c")]).toEqual([undefined, 1, 3]);

    now += 150;
    expect(cache.get("a")).toBeUndefined();

    let calls = 0, resolveLoad;
    const loadA = cache.load("x", () => { calls++; return new Promise((r) => { resolveLoad = r; }); });
    const loadB = cache.load("x", () => { calls++; return Promise.resolve("unused"); });
    expect(calls).toBe(1);
    resolveLoad("done");
    expect(await Promise.all([loadA, loadB])).toEqual(["done", "done"]);
    expect(cache.peek("x")).toBe("done");

    let resolveStale;
    const stale = cache.load("y", () => new Promise((r) => { resolveStale = r; }));
    cache.clear();
    resolveStale("late");
    expect(await stale).toBe("late");
    expect(cache.peek("y")).toBeUndefined();
  } finally {
    clock.mockRestore();
  }
});

test("createSerialQueue runs jobs strictly in order and continues after rejection", async () => {
  const queue = createSerialQueue();
  const order = [];
  let releaseFirst;
  const first = queue.run(() => new Promise((r) => { order.push("start-1"); releaseFirst = r; }));
  const second = queue.run(() => { order.push("fail-2"); throw new Error("boom"); }).catch((e) => e.message);
  const third = queue.run(() => { order.push("run-3"); return "ok"; });
  expect(order).toEqual(["start-1"]);
  releaseFirst("one");
  expect([await first, await second, await third]).toEqual(["one", "boom", "ok"]);
  expect(order).toEqual(["start-1", "fail-2", "run-3"]);
});
