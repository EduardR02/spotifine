import { expect, test } from "bun:test";
import { createCanvasLookups, createCanvasOwner } from "./canvas.js";

const settle = async () => { for (let i = 0; i < 8; i++) await Promise.resolve(); };

/** A panel: its lookups (answered by hand), the loops it holds decoded, and
    every picture it was handed. */
function panel() {
  const requests = [];
  const lookups = createCanvasLookups((id) => new Promise((resolve, reject) => requests.push({ id, resolve, reject })));
  const decoded = new Set();
  const changes = [];
  const owner = createCanvasOwner({
    lookups,
    decoded: (url) => decoded.has(url),
    changed: (picture) => changes.push(picture),
  });
  const p = {
    owner, lookups, requests, decoded, changes,
    get picture() { return changes.at(-1); },
    /** The haze's sources, in order, from the first picture after `from`. */
    hazeSince(from) {
      const out = [];
      for (const { haze } of changes.slice(from)) if (out.at(-1) !== haze) out.push(haze);
      return out;
    },
    /** What the panel showed, in order, from `from` on: "loop:<url>" or
        "cover:<record>", one entry per change of the picture. */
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
    get mark() { return changes.length; },
    play: (key, ahead = "", { enabled = true, visible = true, cover = key || null } = {}) =>
      owner.update({ key, cover, enabled, visible, ahead }),
  };
  return p;
}

/** A panel showing record `key`'s loop (or its cover, for `loop` null). */
async function showing(key, loop) {
  const p = panel();
  p.play(key);
  p.requests[0].resolve(loop ? { url: loop } : null);
  await settle();
  if (loop) p.owner.arrive(loop);
  return p;
}

test("a record known to have no Canvas lights the haze from its cover at once", async () => {
  const p = panel();
  p.play("a");
  p.requests[0].resolve(null);
  await settle();
  p.play("b");
  const mark = p.changes.length;
  p.play("a");
  expect(p.requests.map((r) => r.id)).toEqual(["a", "b"]);
  expect(p.picture).toMatchObject({ url: "", haze: "cover", shown: { loop: "", cover: "a", swap: false } });
  expect(p.hazeSince(mark)).toEqual(["cover"]);
});

test("a known Canvas already decoded is the picture and the haze's source at the change", async () => {
  const p = panel();
  p.play("a");
  p.requests[0].resolve({ url: "loop-a" });
  await settle();
  p.play("b");
  p.decoded.add("loop-a");
  const mark = p.changes.length;
  p.play("a");
  expect(p.picture).toMatchObject({ url: "loop-a", ready: true, haze: "video", shown: { loop: "loop-a", cover: "a", swap: true } });
  expect(p.hazeSince(mark)).toEqual(["video"]);
});

test("a known Canvas still decoding shows the cover immediately and switches to video on first frame", async () => {
  const p = panel();
  p.play("a");
  p.requests[0].resolve({ url: "loop-a" });
  await settle();
  p.play("b");
  const mark = p.changes.length;
  p.play("a");
  expect(p.picture).toMatchObject({ url: "loop-a", ready: false, haze: "cover", shown: { loop: "", cover: "a", swap: false } });
  p.owner.arrive("loop-a");
  expect(p.picture).toMatchObject({ ready: true, haze: "video", shown: { loop: "loop-a", cover: "a", swap: true } });
  expect(p.hazeSince(mark)).toEqual(["cover", "video"]);
});

test("an unknown record shows its cover immediately without holding on the lookup, then upgrades to Canvas when decoded", async () => {
  const p = await showing("a", "loop-a");
  const mark = p.mark;
  p.play("b");
  expect(p.requests.map((r) => r.id)).toEqual(["a", "b"]);
  expect(p.picture).toMatchObject({ url: "", ready: false, haze: "cover", shown: { loop: "", cover: "b", swap: false } });
  p.requests[1].resolve({ url: "loop-b" });
  await settle();
  expect(p.picture).toMatchObject({ url: "loop-b", ready: false, haze: "cover", shown: { loop: "", cover: "b", swap: false } });
  p.owner.arrive("loop-b");
  expect(p.picture).toMatchObject({ url: "loop-b", ready: true, haze: "video", shown: { loop: "loop-b", cover: "b", swap: true } });
  expect(p.shownSince(mark)).toEqual(["cover:b", "loop:loop-b"]);
  expect(p.hazeSince(mark)).toEqual(["cover", "video"]);
});

test("switching to a record without Canvas settles in one step on the click", async () => {
  const p = await showing("a", "loop-a");
  const mark = p.mark;
  p.play("b");
  expect(p.picture).toMatchObject({ url: "", haze: "cover", shown: { loop: "", cover: "b", swap: false } });
  p.requests[1].resolve(null);
  await settle();
  expect(p.shownSince(mark)).toEqual(["cover:b"]);
  expect(p.hazeSince(mark)).toEqual(["cover"]);
});

test("a failed lookup stays on the cover and is asked again on the next visit", async () => {
  const p = panel();
  p.play("a");
  p.requests[0].reject(new Error("offline"));
  await settle();
  expect(p.picture).toMatchObject({ url: "", haze: "cover", shown: { loop: "", cover: "a" } });
  p.play("b");
  p.play("a");
  expect(p.requests.map((r) => r.id)).toEqual(["a", "b", "a"]);
});

test("a superseded record's answer and frame never land on the next one", async () => {
  const p = panel();
  p.play("a");
  p.play("b");
  p.requests[0].resolve({ url: "loop-a" });
  await settle();
  expect(p.picture).toMatchObject({ url: "", haze: "cover", shown: { loop: "", cover: "b" } });
  p.owner.arrive("loop-a");
  expect(p.picture).toMatchObject({ ready: false, haze: "cover" });
  // a's answer is kept all the same: going back to it needs no request.
  expect(p.lookups.peek("a")).toBe("loop-a");
  p.requests[1].resolve({ url: "loop-b" });
  await settle();
  p.owner.arrive("loop-b");
  expect(p.picture).toMatchObject({ url: "loop-b", ready: true, haze: "video", shown: { loop: "loop-b", cover: "b" } });
});

test("rapid skips follow each cover immediately and only accept the final record's Canvas", async () => {
  const p = await showing("a", "loop-a");
  const mark = p.mark;
  for (const key of ["b", "c", "d"]) p.play(key);
  for (const request of p.requests.slice(1, 3)) request.resolve({ url: `loop-${request.id}` });
  await settle();
  p.owner.arrive("loop-b");
  p.owner.arrive("loop-c");
  expect(p.picture).toMatchObject({ url: "", haze: "cover", shown: { loop: "", cover: "d" } });
  p.requests[3].resolve({ url: "loop-d" });
  await settle();
  p.owner.arrive("loop-d");
  expect(p.shownSince(mark)).toEqual(["cover:b", "cover:c", "cover:d", "loop:loop-d"]);
  expect(p.picture).toMatchObject({ url: "loop-d", ready: true, haze: "video" });
});

test("Canvas off asks for nothing and warms nothing; on again asks without hiding the cover", async () => {
  const p = panel();
  p.play("a", "b", { enabled: false });
  expect(p.picture).toMatchObject({ url: "", haze: "cover", warm: "", shown: { loop: "", cover: "a" } });
  expect(p.requests).toHaveLength(0);
  p.play("a", "b");
  expect(p.picture).toMatchObject({ haze: "cover", shown: { loop: "", cover: "a" } });
  expect(p.requests.map((r) => r.id)).toEqual(["a", "b"]);
  p.requests[0].resolve({ url: "loop-a" });
  p.requests[1].resolve({ url: "loop-b" });
  await settle();
  expect(p.picture).toMatchObject({ url: "loop-a", warm: "loop-b" });
  p.owner.arrive("loop-a");
  expect(p.picture).toMatchObject({ haze: "video", shown: { loop: "loop-a", cover: "a" } });
  p.play("a", "b", { enabled: false });
  expect(p.picture).toMatchObject({ url: "", haze: "cover", warm: "", shown: { loop: "", cover: "a" } });
});

test("a window nobody can see asks nothing until it is seen", async () => {
  const p = panel();
  p.play("a", "b", { visible: false });
  expect(p.requests).toHaveLength(0);
  expect(p.picture.warm).toBe("");
  p.play("a", "b");
  expect(p.requests.map((r) => r.id)).toEqual(["a", "b"]);
  expect(p.picture).toMatchObject({ haze: "cover", shown: { loop: "", cover: "a" } });
});

test("the record the engine fetches ahead is warmed, and an advance onto it goes straight to video", async () => {
  const p = await showing("a", "loop-a");
  p.play("a", "b");
  p.requests[1].resolve({ url: "loop-b" });
  await settle();
  expect(p.picture).toMatchObject({ url: "loop-a", warm: "loop-b" });
  p.decoded.add("loop-b");
  const mark = p.mark;
  p.play("b", "");
  expect(p.picture).toMatchObject({ url: "loop-b", ready: true, haze: "video", warm: "" });
  expect(p.shownSince(mark)).toEqual(["loop:loop-b"]);
  expect(p.hazeSince(mark)).toEqual(["video"]);
  expect(p.requests).toHaveLength(2);
});

test("a preload made obsolete takes its warmed loop with it", async () => {
  const p = panel();
  p.play("a", "b");
  p.requests[0].resolve(null);
  p.requests[1].resolve({ url: "loop-b" });
  await settle();
  expect(p.picture.warm).toBe("loop-b");
  p.play("a", "c");
  expect(p.picture.warm).toBe("");
  p.requests[2].resolve({ url: "loop-c" });
  await settle();
  expect(p.picture.warm).toBe("loop-c");
  p.play("x", "");
  expect(p.picture.warm).toBe("");
  p.play("x", "d");
  p.play("x", "");
  p.requests.find((r) => r.id === "d").resolve({ url: "loop-d" });
  await settle();
  expect(p.picture.warm).toBe("");
});

test("an episode has no Canvas, and the song after it is still warmed", async () => {
  const p = panel();
  p.play("", "b");
  expect(p.picture).toMatchObject({ url: "", haze: "cover" });
  expect(p.requests.map((r) => r.id)).toEqual(["b"]);
  p.requests[0].resolve({ url: "loop-b" });
  await settle();
  expect(p.picture.warm).toBe("loop-b");
});

test("repeat-one fetches the playing record ahead, which is not warmed twice", () => {
  const p = panel();
  p.play("a", "a");
  expect(p.requests.map((r) => r.id)).toEqual(["a"]);
  expect(p.picture.warm).toBe("");
});

test("a loop that fails falls back to cover, and the previous loop's events cannot land", async () => {
  const p = await showing("a", "loop-a");
  p.play("b");
  p.owner.arrive("loop-a");
  expect(p.picture).toMatchObject({ url: "", ready: false, haze: "cover", shown: { loop: "", cover: "b" } });
  p.requests[1].resolve({ url: "loop-b" });
  await settle();
  p.owner.fail("loop-b");
  expect(p.picture).toMatchObject({ url: "", haze: "cover", shown: { loop: "", cover: "b", swap: false } });
});

test("a closed panel publishes nothing more", async () => {
  const p = panel();
  p.play("a", "b");
  const count = p.changes.length;
  p.owner.dispose();
  p.requests[0].resolve({ url: "loop-a" });
  p.requests[1].resolve({ url: "loop-b" });
  await settle();
  p.owner.arrive("loop-a");
  expect(p.changes).toHaveLength(count);
});

test("lookups are shared while in flight, kept when answered, and forgotten with the account", async () => {
  let calls = 0;
  let answer;
  const lookups = createCanvasLookups(() => (calls++, new Promise((resolve) => { answer = resolve; })));
  const first = lookups.lookup("a");
  const second = lookups.lookup("a");
  expect(calls).toBe(1);
  answer({ url: "loop-a" });
  expect(await Promise.all([first, second])).toEqual(["loop-a", "loop-a"]);
  expect(lookups.peek("a")).toBe("loop-a");
  await lookups.lookup("a");
  expect(calls).toBe(1);

  const late = lookups.lookup("b");
  lookups.forget();
  answer(null);
  expect(await late).toBe("");
  expect(lookups.peek("a")).toBeUndefined();
  expect(lookups.peek("b")).toBeUndefined();
});

test("the lookup memory is bounded, oldest first", async () => {
  const lookups = createCanvasLookups((id) => ({ url: `loop-${id}` }), 2);
  for (const id of ["a", "b", "c"]) await lookups.lookup(id);
  expect(lookups.peek("a")).toBeUndefined();
  expect(lookups.peek("c")).toBe("loop-c");
});

test("the cover/Canvas choice toggles both the loop and the haze, and resets on the next record", async () => {
  const p = await showing("a", "loop-a");
  let mark = p.mark;
  p.owner.swap();
  expect(p.shownSince(mark)).toEqual(["cover:a"]);
  expect(p.picture).toMatchObject({ haze: "cover", shown: { loop: "", cover: "a", swap: true } });
  mark = p.mark;
  p.owner.swap();
  expect(p.shownSince(mark)).toEqual(["loop:loop-a"]);
  expect(p.picture.haze).toBe("video");
  p.play("b");
  p.requests[1].resolve({ url: "loop-b" });
  await settle();
  p.owner.arrive("loop-b");
  expect(p.picture).toMatchObject({ haze: "video", shown: { loop: "loop-b", cover: "b", swap: true } });
});

test("the record's own cover updates in place while shown", async () => {
  const p = await showing("a", null);
  let mark = p.mark;
  p.play("a", "", { cover: "a2" });
  expect(p.shownSince(mark)).toEqual(["cover:a2"]);
  mark = p.mark;
  p.play("b", "", { cover: "b1" });
  p.play("b", "", { cover: "b2" });
  expect(p.shownSince(mark)).toEqual(["cover:b1", "cover:b2"]);
});

test("closing during lookup keeps the displayed picture and adopts the cached answer on reopen", async () => {
  const p = await showing("a", "loop-a");
  p.play("b");
  expect(p.picture.shown).toMatchObject({ loop: "", cover: "b" });
  const mark = p.mark;
  p.play("b", "", { visible: false });
  p.requests[1].resolve({ url: "loop-b" });
  await settle();
  p.owner.arrive("loop-b");
  expect(p.picture).toMatchObject({ url: "", ready: false, haze: "cover", shown: { loop: "", cover: "b" } });
  expect(p.shownSince(mark)).toEqual([]);
  p.play("b");
  expect(p.requests).toHaveLength(2);
  expect(p.picture).toMatchObject({ url: "loop-b", ready: false, haze: "cover" });
  p.owner.arrive("loop-b");
  expect(p.picture).toMatchObject({ haze: "video", shown: { loop: "loop-b", cover: "b" } });
});

test("hidden record changes retain the last picture until reopening", () => {
  const p = panel();
  p.play("a", "", { enabled: false });
  const mark = p.mark;
  p.play("b", "", { enabled: false, visible: false });
  p.play("c", "", { enabled: false, visible: false });
  expect(p.picture.shown.cover).toBe("a");
  expect(p.shownSince(mark)).toEqual([]);
  expect(p.requests).toHaveLength(0);
  p.play("c", "", { enabled: false });
  expect(p.picture.shown.cover).toBe("c");
});

test("hidden episodes retain artwork and reveal only the latest cover on resume", () => {
  const p = panel();
  p.play("", "", { cover: "episode-a" });
  const mark = p.mark;
  p.play("", "", { visible: false, cover: "episode-b" });
  p.play("", "", { visible: false, cover: "episode-c" });
  expect(p.picture.shown.cover).toBe("episode-a");
  expect(p.shownSince(mark)).toEqual([]);
  expect(p.requests).toHaveLength(0);
  p.play("", "", { cover: "episode-c" });
  expect(p.picture.shown.cover).toBe("episode-c");
});
