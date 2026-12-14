import { afterAll, beforeAll, expect, test } from "bun:test";
import { compileModule } from "svelte/compiler";
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join, resolve } from "node:path";
import { pathToFileURL } from "node:url";
import { types } from "node:util";
import { installTauriMock, settle } from "./test-tauri-mock.js";

/* Compiles state.svelte.js against Svelte's real client runtime to test true reactivity
   and raw-list identity without disturbing the shared uncompiled instance used elsewhere. */
const here = dirname(new URL(import.meta.url).pathname.replace(/^\/([A-Za-z]:)/, "$1"));
const runtimeUrl = pathToFileURL(Bun.resolveSync("svelte/internal/client", here)).href;
let outDir, state, $, mock, activeInvoke;
const commands = [];

function compileHub() {
  const file = resolve(here, "state.svelte.js");
  const { js } = compileModule(readFileSync(file, "utf8"), { filename: file, generate: "client" });
  const code = js.code.replace(/(from\s+|import\s*\(\s*)(["'])([^"']+)\2/g, (_, lead, quote, spec) => {
    const target = spec.startsWith(".") ? resolve(here, spec) : Bun.resolveSync(spec, here);
    if (target.endsWith(".svelte.js")) throw new Error(`compile ${spec} too before relying on it here`);
    return `${lead}${quote}${pathToFileURL(target).href}${quote}`;
  });
  outDir = mkdtempSync(join(tmpdir(), "spotifine-hub-"));
  const out = join(outDir, "state.compiled.js");
  writeFileSync(out, code);
  return pathToFileURL(out).href;
}

beforeAll(async () => {
  mock = installTauriMock((command, args) => {
    if (activeInvoke) return activeInvoke(command, args);
    if (command === "get_state") return new Promise(() => {});
    commands.push({ command, args });
    return Promise.resolve(null);
  });
  $ = await import(runtimeUrl);
  state = await import(compileHub());
  await state.initEvents();
});

afterAll(() => {
  mock.restore();
  if (outDir) rmSync(outDir, { recursive: true, force: true });
});

const row = (id, extra = {}) => ({
  id, uri: `spotify:track:${id}`, name: `Track ${id}`, artist_names: ["Artist"], artist_ids: ["artist"],
  duration_ms: 180_000, cached: false, context: "", ...extra,
});
const rowsN = (prefix, n = 12) => Array.from({ length: n }, (_, i) => row(`${prefix}-${i}`));
const cmds = (list) => list.map((r) => r.command);
const countCmd = (list, name) => list.filter((r) => r.command === name).length;
const lastCommand = (name) => commands.filter((e) => e.command === name).at(-1)?.args;
const cachePayload = (audio, covers) => ({ audio: { files: audio, bytes: audio * 100 }, covers: { files: covers, bytes: covers * 100 } });

function watch(read) {
  const seen = [];
  const stop = $.effect_root(() => { $.render_effect(() => { seen.push(read()); }); });
  return { seen, stop };
}

function withFakeClock(run) {
  const realSetTimeout = globalThis.setTimeout, realClearTimeout = globalThis.clearTimeout, realNow = performance.now;
  const timers = new Map();
  let nextTimer = 0;
  const clock = { now: 1_000_000 };
  globalThis.setTimeout = (callback, delay) => (timers.set(++nextTimer, { callback, delay }), nextTimer);
  globalThis.clearTimeout = (id) => timers.delete(id);
  performance.now = () => clock.now;
  const tick = () => {
    const pending = [...timers.entries()];
    timers.clear();
    for (const [, entry] of pending) entry.callback();
  };
  try {
    run({ timers, clock, tick });
  } finally {
    state.applyPlayback({ playing: false });
    state.setPlayheadVisible(true);
    globalThis.setTimeout = realSetTimeout;
    globalThis.clearTimeout = realClearTimeout;
    performance.now = realNow;
  }
}

let operationAccount = 0;
async function withDeferredCommands(run) {
  const pending = [];
  state.navigate("library");
  state.applyPlayback({ auth_state: "ready", username: `compiled-operations-${++operationAccount}`,
    playing: false, shuffle: false, current_index: -1, current_uri: null, context: "", queue: [] });
  activeInvoke = (command, args) => new Promise((resolve, reject) => pending.push({ command, args, resolve, reject }));
  try {
    await run(pending);
  } finally {
    state.applySession({ auth_state: "logged_out", username: null });
    state.applyPlayback({ playing: false });
    activeInvoke = null;
  }
}

async function installCatalogue(pending, id, offset = 9, atTail = false, n = 12) {
  const tracks = rowsN(id, n);
  const idx = atTail ? n - 1 : 0;
  state.applyPlayback({ queue: tracks, queue_revision: 0, current_index: idx, current_uri: tracks[idx].uri,
    output_device_id: "local", context: `artist:${id}` });
  const setup = state.playCatalogueContext([{ tracks }], id, ["albums"], offset, 0);
  pending[0].resolve(null);
  await setup;
  return { id, tracks };
}

test("a playlist page is a raw snapshot: Play hands IPC the plain rows themselves", async () => {
  const rows = [row("a"), row("b"), row("c")];
  state.detail.playlist = { id: "p-plain", tracks: rows };
  const open = state.detail.playlist.tracks;
  expect(open).toBe(rows);
  expect(types.isProxy(open[0])).toBe(false);

  await state.api.playQueue(open, 1, "playlist:p-plain");
  const play = lastCommand("play_queue");
  expect(types.isProxy(play.queue)).toBe(false);
  expect(play.queue).toBe(rows);
  expect(play.queue.some((t) => types.isProxy(t))).toBe(false);

  await state.api.playQueue(open.slice().reverse(), 0, "playlist:p-plain");
  expect(lastCommand("play_queue").queue.some((t) => types.isProxy(t))).toBe(false);

  await state.api.addQueueBatch([row("d"), row("e", { context: "album:x" })], "playlist:p-plain");
  const batch = lastCommand("add_queue_batch");
  expect(types.isProxy(batch.tracks)).toBe(false);
  expect(batch.tracks.some((t) => types.isProxy(t))).toBe(false);
  expect(batch.tracks[1].context).toBe("playlist:p-plain");
});

test("download marks reach plain playlist rows and arbitrary raw lists reactively via isCached", () => {
  state.detail.playlist = { id: "p-marks", tracks: [row("m1"), row("m2"), row("m3")] };
  const rows = state.detail.playlist.tracks;
  const list = $.state([row("l1"), row("l2")]);
  const v1 = watch(() => state.detail.playlist.tracks.map((t) => state.isCached(t)));
  const v2 = watch(() => $.get(list).map((t) => state.isCached(t)));
  try {
    expect(v1.seen.at(-1)).toEqual([false, false, false]);
    state.applyPlayback({ cached_ids: ["m2", "l2"] });
    $.flush();
    expect(v1.seen.at(-1)).toEqual([false, true, false]);
    expect(v2.seen.at(-1)).toEqual([false, true]);
    expect(state.detail.playlist.tracks).toBe(rows);
    expect(types.isProxy(rows[1])).toBe(false);

    state.applyPlayback({ uncached_ids: ["m2"] });
    $.flush();
    expect(v1.seen.at(-1)).toEqual([false, false, false]);
  } finally {
    v1.stop();
    v2.stop();
  }
});

test("a background refresh keeps the open list when nothing moved and replaces only the row that did", () => {
  state.navigate("playlist", "p-refresh");
  const rows = [row("r1"), row("r2", { play_count: 5 }), row("r3")];
  state.detail.playlist = { id: "p-refresh", name: "Before", tracks: rows };
  const counts = watch(() => state.detail.playlist?.tracks.map((t) => t.play_count ?? null));
  try {
    mock.emit("playlist", { id: "p-refresh", name: "After", tracks: rows.map((t) => ({ ...t })) });
    $.flush();
    expect([state.detail.playlist.name, state.detail.playlist.tracks]).toEqual(["After", rows]);

    mock.emit("playlist", { id: "p-refresh", name: "After", tracks: rows.map((t, i) => ({ ...t, play_count: i === 1 ? 6 : t.play_count })) });
    $.flush();
    const refreshed = state.detail.playlist.tracks;
    expect(refreshed).not.toBe(rows);
    expect([refreshed[0], refreshed[2]]).toEqual([rows[0], rows[2]]);
    expect(refreshed[1]).not.toBe(rows[1]);
    expect([refreshed[1].play_count, rows[1].play_count]).toEqual([6, 5]);
    expect(counts.seen.at(-1)).toEqual([null, 6, null]);

    const other = [row("r9")];
    mock.emit("playlist", { id: "p-refresh", tracks: other });
    $.flush();
    expect(state.detail.playlist.tracks).toBe(other);
  } finally {
    counts.stop();
    state.detail.playlist = null;
  }
});

test("the queue is held as plain rows and reactive readers follow marks, revisions, and order updates", () => {
  const rows = [row("raw-q1", { name: "First" }), row("raw-q2", { name: "Second" }), row("raw-q3", { name: "Third" })];
  state.applyPlayback({ queue: rows, queue_revision: 900, upcoming: [1, 2], order_revision: 900, current_index: 0 });
  expect(state.playback.queue).toBe(rows);
  expect([types.isProxy(state.playback.queue), types.isProxy(state.playback.queue[0]), types.isProxy(state.playback.upcoming)]).toEqual([false, false, false]);

  const nowPlaying = watch(() => state.playback.queue[state.playback.current_index]?.name);
  const upNext = watch(() => state.playback.queue[state.playback.upcoming[0]]?.name ?? null);
  const marks = watch(() => state.playback.queue.map((t) => state.isCached(t)));
  try {
    expect([nowPlaying.seen.at(-1), upNext.seen.at(-1), marks.seen.at(-1)]).toEqual(["First", "Second", [false, false, false]]);
    state.applyPlayback({ cached_ids: ["raw-q2"] });
    $.flush();
    expect(marks.seen.at(-1)).toEqual([false, true, false]);
    expect(state.playback.queue).toBe(rows);

    state.applyPlayback({ queue: rows.map((t) => ({ ...t })), queue_revision: 900, position_ms: 1_000 });
    expect(state.playback.queue).toBe(rows);

    const fresh = [row("raw-q4", { name: "Fourth" }), row("raw-q2", { name: "Second", cached: true })];
    state.applyPlayback({ queue: fresh, queue_revision: 901, upcoming: [0], order_revision: 901, current_index: 1 });
    $.flush();
    expect([state.playback.queue, nowPlaying.seen.at(-1), upNext.seen.at(-1), marks.seen.at(-1)]).toEqual([fresh, "Second", "Fourth", [false, true]]);

    state.applyPlayback({ upcoming: [], order_revision: 902 });
    $.flush();
    expect(upNext.seen.at(-1)).toBeNull();
    expect(state.playback.queue).toBe(fresh);
  } finally {
    nowPlaying.stop();
    upNext.stop();
    marks.stop();
  }
});

test("the playhead ticker stops while hidden, resumes at current time, and handles resync/pause while hidden", () => {
  withFakeClock(({ timers, clock, tick }) => {
    state.setPlayheadVisible(true);
    state.applyPlayback({ playing: true, buffering: false, audible_playback_speed: 1, duration_ms: 600_000, position_ms: 10_000 });
    expect(timers.size).toBe(1);
    expect([...timers.values()][0].delay).toBe(1002);
    const bar = watch(() => state.positionMs());
    try {
      clock.now += 1_000;
      tick();
      $.flush();
      expect([bar.seen.at(-1), timers.size]).toEqual([11_000, 1]);

      state.setPlayheadVisible(false);
      expect(timers.size).toBe(0);
      state.applyPlayback({ playing: true, buffering: false });
      expect(timers.size).toBe(0);
      const hiddenRenders = bar.seen.length;
      clock.now += 30_000;
      $.flush();
      expect(bar.seen.length).toBe(hiddenRenders);

      state.setPlayheadVisible(true);
      $.flush();
      expect([bar.seen.at(-1), timers.size]).toEqual([41_000, 1]);

      clock.now += 200;
      mock.emit("position", 41_150);
      $.flush();
      expect([bar.seen.at(-1), timers.size, [...timers.values()][0].delay]).toEqual([41_150, 1, 852]);
      clock.now += 850;
      tick();
      $.flush();
      expect(bar.seen.at(-1)).toBe(42_000);

      // Resync arriving before restore + pause while hidden
      state.applyPlayback({ playing: true, buffering: false, audible_playback_speed: 1, duration_ms: 600_000, position_ms: 50_000 });
      state.setPlayheadVisible(false);
      clock.now += 5_000;
      mock.emit("position", 54_900);
      expect(timers.size).toBe(0);
      clock.now += 1_000;
      state.setPlayheadVisible(true);
      $.flush();
      expect([bar.seen.at(-1), timers.size]).toEqual([55_900, 1]);

      state.setPlayheadVisible(false);
      clock.now += 2_000;
      state.applyPlayback({ playing: false, position_ms: 57_000 });
      clock.now += 60_000;
      state.setPlayheadVisible(true);
      $.flush();
      expect([timers.size, bar.seen.at(-1)]).toEqual([0, 57_000]);
    } finally {
      bar.stop();
    }
  });
});

test("playlist row receipts reuse only the acknowledged projection, with exact duplicate indices", async () => {
  await withDeferredCommands(async (pending) => {
    const rows = [row("dup"), row("middle"), row("dup", { added_at: 123 })];
    const source = "playlist:p", list = new state.PlaylistRowQueue(rows, source);
    const ack = (install, revision) => ({ receipt: { install, revision }, queue_revision: revision });
    const first = list.play(2);
    expect(pending[0].args).toEqual({ selection: { rows }, index: 2, context: source });
    pending[0].resolve(ack("first", 17));
    await first;

    Object.defineProperty(rows, "some", { value() { throw new Error("scanned an acknowledged projection"); }, configurable: true });
    const second = list.play(0);
    expect(pending[1].args).toEqual({ selection: { reuse: ack("first", 17).receipt }, index: 0, context: source });
    pending[1].resolve(ack("first", 17));
    await second;
    delete rows.some;
    state.applyPlayback({ queue: rows, queue_revision: 17 });
    expect(list.installed).toBe(true);

    const sortedRows = [rows[2], rows[1], rows[0]];
    const sorted = new state.PlaylistRowQueue(sortedRows, source);
    const reordered = sorted.play(0);
    expect(pending[2].args.selection.rows).toBe(sortedRows);
    pending[2].resolve(ack("sorted", 18));
    await reordered;
    const stale = sorted.play(2);
    pending[3].resolve(null);
    await settle();
    expect(pending[4].args).toEqual({ selection: { rows: sortedRows }, index: 2, context: source });
    pending[4].resolve(ack("replacement", 20));
    expect(await stale).toBe(true);
    state.applyPlayback({ queue: sortedRows, queue_revision: 20 });
    expect([sorted.installed, list.installed]).toEqual([true, false]);
  });
});

test("fresh playlist Shuffle bypasses reuse and a receiptless jump still succeeds", async () => {
  await withDeferredCommands(async (pending) => {
    const rows = [row("first"), row("second")];
    const context = "playlist:p", queue = new state.PlaylistRowQueue(rows, context);
    const started = queue.play(0);
    pending[0].resolve({ receipt: { install: "initial", revision: 9 }, queue_revision: 9 });
    await started;
    state.applyPlayback({ queue: rows, queue_revision: 9 });
    expect(queue.installed).toBe(true);

    const shuffled = queue.play(0, { automaticStart: true, forceShuffle: true });
    expect(pending[1].args).toEqual({ selection: { rows }, index: 0, context, automaticStart: true, forceShuffle: true });
    pending[1].resolve({ receipt: { install: "shuffled", revision: 10 }, queue_revision: 10 });
    await shuffled;

    const changedProjection = new state.PlaylistRowQueue([rows[1], rows[0]], context);
    const jump = changedProjection.play(0);
    pending[2].resolve({ receipt: null, queue_revision: 10 });
    expect(await jump).toBe(true);
    state.applyPlayback({ queue: rows, queue_revision: 10 });
    expect(changedProjection.installed).toBe(false);

    const anotherJump = changedProjection.play(1);
    expect(pending[3].args).toEqual({ selection: { rows: [rows[1], rows[0]] }, index: 1, context });
    pending[3].resolve({ receipt: null, queue_revision: 10 });
    await anotherJump;
  });
});

test("resuming a playlist cancels a stale lazy tail and does not roll back authoritative playback", async () => {
  await withDeferredCommands(async (pending) => {
    const { tracks } = await installCatalogue(pending, "interrupted", 4, false, 12);
    state.applyPlayback({ output_device_id: "", current_index: 11, current_uri: tracks[11].uri });
    const backfill = state.maybeBackfillLazyQueue();
    expect(pending[1].command).toBe("browse_artist_catalogue");
    const olderPlay = state.api.play().catch((error) => error);
    const members = [[tracks[0].uri, null], [tracks[0].uri, null]];
    const resume = state.api.resumePlaylistQueue("saved", members).catch((error) => error);
    expect(pending[3]).toMatchObject({ command: "resume_playlist_queue", args: { playlistId: "saved", members } });

    pending[2].reject(new Error("superseded play"));
    await olderPlay;
    expect(state.playback.playing).toBe(true);
    pending[1].resolve({ releases: [{ tracks: [row("old tail")] }], next_offset: null });
    await backfill;
    expect(countCmd(pending, "add_queue_batch")).toBe(0);

    state.applyPlayback({ playing: false });
    pending[3].reject(new Error("resume failed"));
    expect((await resume).message).toBe("resume failed");
    expect(state.playback.playing).toBe(false);
  });
});

test("playlist membership verification applies before detail arrives and does not qualify a different snapshot", async () => {
  await withDeferredCommands(async (pending) => {
    state.navigate("playlist", "verified");
    state.loadDetail();
    mock.emit("playlist_membership_verified", { id: "verified", snapshot_id: "old" });
    pending[0].resolve({ id: "verified", snapshot_id: "new", tracks: [], rows_complete: true, membership_fresh: false });
    await settle();
    expect(state.detail.playlist.membership_fresh).toBe(false);

    state.navigate("playlist", "early");
    state.loadDetail();
    mock.emit("playlist_membership_verified", { id: "early", snapshot_id: "matched" });
    pending[1].resolve({ id: "early", snapshot_id: "matched", tracks: [], rows_complete: true, membership_fresh: false });
    await settle();
    expect(state.detail.playlist.membership_fresh).toBe(true);
  });
});

test("a fresh playlist command result needs no background event, even with an unchanged snapshot", async () => {
  await withDeferredCommands(async (pending) => {
    const id = "playlist-refresh-command";
    state.navigate("playlist", id);
    const previous = { id, snapshot_id: "same", tracks: [row("a"), row("b")], rows_complete: true, membership_fresh: true };
    state.detail.playlist = previous;
    const page = { ...previous, tracks: [previous.tracks[1], previous.tracks[0]] };
    const controller = new AbortController();
    try {
      const reading = state.api.refreshPlaylist(id, controller.signal);
      pending[0].resolve(page);
      await expect(reading).resolves.toBe(page);
    } finally { controller.abort(); }
  });
});

test("playlist refresh verifies cached rows by matching snapshot, not by blessing the optimistic order", async () => {
  await withDeferredCommands(async (pending) => {
    const id = "playlist-refresh-cache";
    state.navigate("playlist", id);
    const cached = { id, snapshot_id: "held", tracks: [row("a"), row("b")], rows_complete: true, membership_fresh: false };
    state.detail.playlist = { ...cached, tracks: cached.tracks.slice().reverse() };

    const controller = new AbortController();
    try {
      let result;
      const reading = state.api.refreshPlaylist(id, controller.signal);
      reading.then((page) => { result = page; }, () => {});
      mock.emit("playlist_membership_verified", { id, snapshot_id: "different" });
      pending[0].resolve(cached);
      await settle();
      expect(result).toBeUndefined();

      mock.emit("playlist_membership_verified", { id, snapshot_id: "held" });
      expect(await reading).toEqual({ ...cached, membership_fresh: true });
    } finally { controller.abort(); }
  });
});

test("playlist recovery rejects both command failure and an unavailable cached refresh", async () => {
  await withDeferredCommands(async (pending) => {
    const id = "playlist-refresh-unavailable";
    state.navigate("playlist", id);
    const controller = new AbortController();
    try {
      const first = state.api.refreshPlaylist(id, controller.signal).catch((error) => error);
      const failure = new Error("offline");
      pending[0].reject(failure);
      expect(await first).toBe(failure);

      const second = state.api.refreshPlaylist(id, controller.signal).catch((error) => error);
      pending[1].resolve({ id, snapshot_id: "held", tracks: [row("cached")], rows_complete: true, membership_fresh: false });
      mock.emit("playlist_membership_unavailable", { id });
      expect((await second).message).toContain("could not verify");
    } finally { controller.abort(); }
  });
});

test("playlist recovery times out a hung command and a later same-view read can succeed", async () => {
  await withDeferredCommands(async (pending) => {
    const id = "playlist-refresh-timeout";
    state.navigate("playlist", id);
    const controller = new AbortController();
    try {
      let timedOut;
      withFakeClock(({ tick }) => {
        timedOut = state.api.refreshPlaylist(id, controller.signal).catch((error) => error);
        tick();
      });
      expect((await timedOut).message).toContain("did not finish");

      const retry = state.api.refreshPlaylist(id, controller.signal);
      const cached = { id, snapshot_id: "same", tracks: [row("old")], rows_complete: true, membership_fresh: false };
      const fresh = { ...cached, tracks: [row("new")], membership_fresh: true };
      pending[0].resolve(cached);
      mock.emit("playlist", fresh); // Background completion can beat the cached command response.
      pending[1].resolve(cached);
      await expect(retry).resolves.toBe(fresh);
    } finally { controller.abort(); }
  });
});

test("cancelling playlist recovery releases it without waiting for the command", async () => {
  await withDeferredCommands(async (pending) => {
    const id = "playlist-refresh-away";
    state.navigate("playlist", id);
    const controller = new AbortController();
    const reading = state.api.refreshPlaylist(id, controller.signal);
    state.navigate("playlist", "different-playlist");
    controller.abort();
    await expect(reading).resolves.toBeNull();
    pending[0].reject(new Error("late failure"));
    await settle();
    expect(state.detail.playlist).toBeNull();
  });
});

test("stale playlist row replies cannot resend across another choice, an edit, or an account transition", async () => {
  await withDeferredCommands(async (pending) => {
    const list = new state.PlaylistRowQueue([row("one"), row("two")], "playlist:p");
    const ack = (install) => ({ receipt: { install, revision: 9 }, queue_revision: 9 });
    const older = list.play(0), newer = list.play(1);
    pending[1].resolve(ack("new"));
    await newer;
    pending[0].resolve(ack("old"));
    await older;
    for (const action of [() => state.api.playQueueIndex(1), () => state.api.removeQueue(0)]) {
      const start = pending.length;
      const stale = list.play(0);
      expect(pending[start].args.selection).toEqual({ reuse: ack("new").receipt });
      const mutation = action();
      pending[start + 1].resolve(null);
      await mutation;
      pending[start].resolve(null);
      expect(await stale).toBe(false);
      expect(pending).toHaveLength(start + 2);
    }
    const stale = list.play(0), request = pending.at(-1);
    state.applySession({ auth_state: "ready", username: "other-account" });
    request.resolve(null);
    expect([await stale, await list.play(1), pending.at(-1)]).toEqual([false, false, request]);
  });
});

test("catalogue play setup respects superseding choices while appends do not cancel shuffle wait", async () => {
  await withDeferredCommands(async (pending) => {
    state.playback.shuffle = true;
    const obsolete = state.playCatalogueContext([{ tracks: [row("old-catalogue")] }], "old-artist", ["albums"], 4, 0);
    expect(cmds(pending)).toEqual(["set_shuffle"]);
    const newer = state.api.playQueue([row("new-playlist")], 0, "playlist:new");
    pending[1].resolve(null);
    await newer;
    pending[0].resolve(null);
    await obsolete;
    await settle();
    expect(cmds(pending)).toEqual(["set_shuffle", "play_queue"]);
    expect([pending[1].args.queue[0].id, pending[1].args.context]).toEqual(["new-playlist", "playlist:new"]);

    // Newer catalogue owns both its play command and its lazy tail
    const base = pending.length;
    state.playback.shuffle = true;
    const old = state.playCatalogueContext([{ tracks: [row("old")] }], "old-artist", ["albums"], 4, 0);
    const current = state.playCatalogueContext([{ tracks: [row("current")] }], "current-artist", ["singles"], 8, 0);
    pending[base + 1].resolve(null);
    await settle();
    expect(pending[base + 2].command).toBe("play_queue");
    state.applyPlayback({ current_index: 0, current_uri: row("current").uri, context: "artist:current-artist",
      queue: [row("current")], queue_revision: 0 });
    pending[base + 2].resolve(null);
    await current;
    expect(pending[base + 3]).toMatchObject({ command: "browse_artist_catalogue", args: { id: "current-artist" } });
    pending[base].resolve(null);
    await old;
    pending[base + 3].resolve({ releases: [{ tracks: [row("tail")] }], next_offset: null });
    await settle();
    expect(pending[base + 4]).toMatchObject({ command: "add_queue_batch", args: { context: "artist:current-artist" } });
    pending[base + 4].resolve(null);
    await settle();
    expect(countCmd(pending.slice(base), "play_queue")).toBe(1);

    // Append does not supersede catalogue play awaiting shuffle
    const base2 = pending.length;
    state.playback.shuffle = true;
    const play = state.playCatalogueContext([{ tracks: [row("catalogue")] }], "artist", ["albums"], null, 0);
    const addition = state.api.addQueueBatch([row("queued")], "playlist:extra");
    pending[base2 + 1].resolve(null);
    await addition;
    pending[base2].resolve(null);
    await settle();
    expect(pending[base2 + 2].command).toBe("play_queue");
    expect(pending[base2 + 2].args.queue[0].id).toBe("catalogue");
    pending[base2 + 2].resolve(null);
    await play;
  });
});

test("queue-index, edits, and transport choices preserve lazy tails and single-flight backfills", async () => {
  await withDeferredCommands(async (pending) => {
    const { tracks } = await installCatalogue(pending, "existing", 4, false, 12);
    const choice = state.api.playQueueIndex(11);
    pending[1].resolve(null);
    await choice;
    state.applyPlayback({ current_index: 11, current_uri: tracks[11].uri });
    const backfill = state.maybeBackfillLazyQueue();
    expect(pending[2].command).toBe("browse_artist_catalogue");
    const identity = state.playbackIdentity();
    pending[2].resolve({ releases: [{ tracks: [row("tail")] }], next_offset: null });
    await settle();
    pending[3].resolve(null);
    await backfill;
    expect(state.playbackIdentity()).toBe(identity);

    state.playback.shuffle = true;
    const obsolete = state.playCatalogueContext([{ tracks: [row("obsolete")] }], "obsolete", ["albums"], null, 0);
    const next = state.api.next();
    pending[5].resolve(null);
    await next;
    pending[4].resolve(null);
    await obsolete;
    expect(cmds(pending)).toEqual(["play_queue", "play_queue_index", "browse_artist_catalogue", "add_queue_batch", "set_shuffle", "next"]);
  });

  // Backfill in flight stays single-flight across explicit queue-index choice
  await withDeferredCommands(async (pending) => {
    const tracks = [row("first"), row("second")];
    state.applyPlayback({ queue: tracks, current_index: 0, current_uri: tracks[0].uri, queue_revision: 0 });
    const play = state.playCatalogueContext([{ tracks }], "in-flight-tail", ["albums"], 4, 0);
    pending[0].resolve(null);
    await play;
    const b1 = state.maybeBackfillLazyQueue();
    const choice = state.api.playQueueIndex(1);
    pending[2].resolve(null);
    await choice;
    const b2 = state.maybeBackfillLazyQueue();
    pending[1].resolve({ releases: [{ tracks: [row("third")] }], next_offset: null });
    await settle();
    expect([countCmd(pending, "browse_artist_catalogue"), countCmd(pending, "add_queue_batch")]).toEqual([1, 1]);
    pending[3].resolve(null);
    await Promise.all([b1, b2]);
    await state.maybeBackfillLazyQueue();
    expect([countCmd(pending, "browse_artist_catalogue"), countCmd(pending, "add_queue_batch")]).toEqual([1, 1]);
  });

  // Removing or moving a queued song keeps artist play-all loading the rest
  await withDeferredCommands(async (pending) => {
    const { tracks } = await installCatalogue(pending, "edit-tail", 6, false, 12);
    const removal = state.api.removeQueue(3);
    pending[1].resolve(null);
    await removal;
    const kept = tracks.filter((_, i) => i !== 3);
    state.applyPlayback({ queue: kept, queue_revision: 0 });
    const move = state.api.moveQueue(5, 2);
    pending[2].resolve(null);
    await move;
    state.applyPlayback({ current_index: 10, current_uri: kept[10].uri });
    const tail = state.maybeBackfillLazyQueue();
    expect(pending[3]).toMatchObject({ command: "browse_artist_catalogue", args: { id: "edit-tail", offset: 6 } });
    pending[3].resolve({ releases: [{ tracks: [row("edit-tail-next")] }], next_offset: null });
    await settle();
    expect(pending[4].command).toBe("add_queue_batch");
    expect(pending[4].args.tracks.map((t) => t.id)).toEqual(["edit-tail-next"]);
    pending[4].resolve(null);
    await tail;
  });
});

test("failed library removal respects authoritative rootlists and serial rollback baselines", async () => {
  await withDeferredCommands(async (pending) => {
    const child = { kind: "playlist", id: "removed" };
    state.setLibrary([{ id: "removed", name: "Removed" }, { id: "kept", name: "Kept" }],
      { fresh: true, tree: [child, { kind: "playlist", id: "kept" }] });
    const view = watch(() => state.library.map((p) => p.id));
    try {
      const removal = state.removeFromLibrary("removed");
      $.flush();
      expect(view.seen.at(-1)).toEqual(["kept"]);
      mock.emit("library", { playlists: [{ id: "kept", name: "Fresh kept" }] });
      pending[0].reject(new Error("late failure"));
      expect(await removal).toBe(false);
      $.flush();
      expect([view.seen.at(-1), state.libraryState.tree, state.library[0].name]).toEqual([["kept"], [{ kind: "playlist", id: "kept" }], "Fresh kept"]);
    } finally {
      view.stop();
    }
  });

  await withDeferredCommands(async (pending) => {
    const tree = [{ kind: "folder", id: "folder", name: "Before", children: [{ kind: "playlist", id: "restore" }] }];
    state.setLibrary([{ id: "restore", name: "Restore" }], { fresh: true, tree });
    const removal = state.removeFromLibrary("restore");
    const rename = state.renameLibraryFolder("folder", "After");
    expect(pending).toHaveLength(1);
    pending[0].reject(new Error("removal failed"));
    expect(await removal).toBe(false);
    await settle();
    expect(state.library.map((p) => p.id)).toEqual(["restore"]);
    expect([state.libraryState.tree[0].children, state.libraryState.tree[0].name]).toEqual([tree[0].children, "After"]);
    pending[1].reject(new Error("rename failed"));
    expect(await rename).toBe(false);
    expect(state.libraryState.tree).toEqual(tree);
  });

  await withDeferredCommands(async (pending) => {
    state.setLibrary([{ id: "same", name: "Before" }], { tree: [{ kind: "playlist", id: "same" }] });
    const removal = state.removeFromLibrary("same");
    const freshTree = [{ kind: "folder", id: "fresh-folder", name: "Fresh", children: [{ kind: "playlist", id: "same" }] }];
    mock.emit("library", { playlists: [{ id: "same", name: "Fresh row" }], playlist_tree: freshTree });
    pending[0].reject(new Error("late failure"));
    expect(await removal).toBe(false);
    expect([state.library.map((p) => p.name), state.libraryState.tree]).toEqual([["Fresh row"], freshTree]);
  });
});

test("cache stats scans and clears serialize, fence obsolete responses, and preserve fresh errors", async () => {
  await withDeferredCommands(async (pending) => {
    const old = state.refreshCacheStats();
    const clear = state.clearCache("audio");
    pending[1].resolve(cachePayload(0, 2));
    await clear;
    const current = state.refreshCacheStats(), shared = state.refreshCacheStats();
    expect(countCmd(pending, "get_cache_stats")).toBe(2);
    pending[0].resolve(cachePayload(9, 9));
    await old;
    expect([state.cacheStats.audio.files, state.cacheStats.covers.files, state.cacheStats.loading]).toEqual([0, 2, true]);
    const sharedAfterOld = state.refreshCacheStats();
    expect(countCmd(pending, "get_cache_stats")).toBe(2);
    pending[2].resolve(cachePayload(1, 2));
    await Promise.all([current, shared, sharedAfterOld]);
    expect([state.cacheStats.audio.files, state.cacheStats.loading]).toEqual([1, false]);
  });

  await withDeferredCommands(async (pending) => {
    const old = state.refreshCacheStats().catch((e) => e);
    const clear = state.clearCache("covers");
    pending[1].resolve(cachePayload(3, 0));
    await clear;
    const current = state.refreshCacheStats().catch((e) => e);
    pending[0].reject(new Error("obsolete scan"));
    expect((await old).message).toBe("obsolete scan");
    expect([state.cacheStats.error, state.cacheStats.loading]).toEqual([null, true]);
    const shared = state.refreshCacheStats().catch((e) => e);
    expect(countCmd(pending, "get_cache_stats")).toBe(2);
    pending[2].reject(new Error("fresh scan"));
    await Promise.all([current, shared]);
    expect(state.cacheStats.error).toContain("fresh scan");
    expect(state.cacheStats.loading).toBe(false);
  });

  await withDeferredCommands(async (pending) => {
    const firstClear = state.clearCache("audio").catch((e) => e);
    const fresh = state.refreshCacheStats();
    pending[1].resolve(cachePayload(5, 6));
    await fresh;
    pending[0].reject(new Error("clear failed"));
    await firstClear;
    expect([state.cacheStats.audio.files, state.cacheStats.error]).toEqual([5, null]);
    const secondClear = state.clearCache("covers").catch((e) => e);
    const failedRead = state.refreshCacheStats().catch((e) => e);
    pending[3].reject(new Error("new read failed"));
    await failedRead;
    pending[2].reject(new Error("older clear failed"));
    await secondClear;
    expect(state.cacheStats.error).toContain("new read failed");
    expect([state.cacheStats.audio.files, state.cacheStats.loading]).toEqual([5, false]);
  });

  await withDeferredCommands(async (pending) => {
    const audio = state.clearCache("audio"), covers = state.clearCache("covers");
    expect(pending.map((r) => r.args.kind)).toEqual(["audio"]);
    pending[0].resolve(cachePayload(0, 7));
    await audio;
    await settle();
    expect(pending.map((r) => r.args.kind)).toEqual(["audio", "covers"]);
    const scan = state.refreshCacheStats();
    pending[1].resolve(cachePayload(0, 0));
    await covers;
    pending[2].resolve(cachePayload(0, 7));
    await scan;
    expect([state.cacheStats.audio.files, state.cacheStats.covers.files, state.cacheStats.loading]).toEqual([0, 0, false]);
  });

  await withDeferredCommands(async (pending) => {
    const measured = state.refreshCacheStats();
    pending[0].resolve(cachePayload(4, 5));
    await measured;
    const oldScan = state.refreshCacheStats();
    const clear = state.clearCache("audio").catch((e) => e);
    pending[2].reject(new Error("disk busy"));
    await clear;
    pending[1].resolve(cachePayload(99, 99));
    await oldScan;
    expect([state.cacheStats.audio.files, state.cacheStats.covers.files, state.cacheStats.loading]).toEqual([4, 5, false]);
    expect(state.cacheStats.error).toContain("disk busy");
  });
});

test("logical playback identity is reactive across duplicate rows and stable through transport and appended rows", async () => {
  await withDeferredCommands(async (pending) => {
    state.applyPlayback({ queue: [row("duplicate"), row("duplicate")], current_index: 0,
      current_uri: row("duplicate").uri, context: "playlist:duplicates", output_device_id: "local", queue_revision: 10 });
    const view = watch(() => state.playbackIdentity());
    try {
      const held = state.playbackIdentity();
      state.applyPlayback({ position_ms: 500, volume: 40, queue_revision: 10 });
      state.applyPlayback({ queue: [row("duplicate"), row("duplicate"), row("tail")], queue_revision: 11 });
      $.flush();
      expect([state.playbackIdentity(), view.seen.length]).toEqual([held, 1]);
      state.applyPlayback({ current_index: 1, current_uri: row("duplicate").uri });
      $.flush();
      expect(view.seen.at(-1)).not.toBe(held);
      const nextRow = state.playbackIdentity();
      const replay = state.api.playQueueIndex(1);
      expect(state.playbackIdentity()).not.toBe(nextRow);
      pending[0].resolve(null);
      await replay;
      const local = state.playbackIdentity();
      state.applyPlayback({ output_device_id: "phone" });
      expect(state.playbackIdentity()).not.toBe(local);
    } finally {
      view.stop();
    }
  });
});

test("account reset and switch fence pending catalogue, collection writes, and cached first pages", async () => {
  await withDeferredCommands(async (pending) => {
    const tree = [{ kind: "folder", id: "folder", name: "Private", children: [{ kind: "playlist", id: "private" }] }];
    state.setLibrary([{ id: "private", name: "Private" }], { fresh: true, tree });
    state.detail.playlist = { id: "private", tracks: [row("private")] };
    state.playback.shuffle = true;
    const play = state.playCatalogueContext([{ tracks: [row("private")] }], "private-artist", ["albums"], 4, 0);
    const removal = state.removeFromLibrary("private");
    const rename = state.renameLibraryFolder("folder", "Queued private");
    const identity = state.playbackIdentity(), epoch = state.sessionEpoch();
    state.applySession({ auth_state: "logged_out", username: null });
    expect(state.sessionEpoch()).not.toBe(epoch);
    expect(state.playbackIdentity()).not.toBe(identity);
    expect([state.library, state.libraryState.tree, state.libraryState.loaded, state.libraryState.fresh, state.detail.playlist])
      .toEqual([[], [], false, false, null]);
    state.applyPlayback({ auth_state: "ready", username: "compiled-new-account", playing: false });
    state.setLibrary([{ id: "new-account", name: "New account" }], { fresh: true, tree: [] });
    pending[0].resolve(null);
    pending[1].reject(new Error("private write failed"));
    await play;
    expect([await removal, await rename]).toEqual([false, false]);
    await settle();
    expect(cmds(pending)).toEqual(["set_shuffle", "delete_playlist"]);
    expect([state.library.map((p) => p.id), state.libraryState.tree, state.detail.playlist]).toEqual([["new-account"], [], null]);
  });

  await withDeferredCommands(async (pending) => {
    const old = state.api.browseLikedSongs().catch((e) => e);
    const oldCat = state.loadCataloguePage("shared-artist", ["albums"], 0, 4).catch((e) => e);
    state.applyPlayback({ auth_state: "ready", username: "collection-new-account", playing: false });
    const current = state.api.browseLikedSongs();
    const cat = state.loadCataloguePage("shared-artist", ["albums"], 0, 4);
    pending[2].resolve({ tracks: [row("new-saved")], next_cursor: null });
    pending[3].resolve({ releases: [{ tracks: [row("new-release")] }], next_offset: null });
    const newPage = await current, newCat = await cat;
    pending[0].resolve({ tracks: [row("old-saved")], next_cursor: null });
    pending[1].resolve({ releases: [{ tracks: [row("old-release")] }], next_offset: null });
    expect(await old).toBeInstanceOf(Error);
    expect(await oldCat).toBeInstanceOf(Error);
    expect(await state.api.browseLikedSongs()).toBe(newPage);
    expect(await state.loadCataloguePage("shared-artist", ["albums"], 0, 4)).toBe(newCat);
    expect([newPage.tracks[0].id, newCat.releases[0].tracks[0].id, pending.length]).toEqual(["new-saved", "new-release", 4]);
  });
});

for (const wasPlaying of [true, false]) {
  test(`${wasPlaying ? "Pause" : "Play"} pressed while an artist play-all is starting applies to the playback that starts`, async () => {
    await withDeferredCommands(async (pending) => {
      const current = row(`press-current-${wasPlaying}`);
      state.applyPlayback({ queue: [current], queue_revision: 0, current_index: 0, current_uri: current.uri,
        playing: wasPlaying, shuffle: true });
      const start = state.playCatalogueContext([{ tracks: [row("press-start")] }], "press-artist", ["albums"], null, 0);
      const identity = state.playbackIdentity();
      state.togglePlay();
      expect([state.playback.playing, state.playbackIdentity(), cmds(pending)]).toEqual([!wasPlaying, identity, ["set_shuffle"]]);
      pending[0].resolve(null);
      await settle();
      expect([pending[1].command, pending[1].args.queue[0].id, pending[1].args.startPaused]).toEqual(["play_queue", "press-start", wasPlaying]);
      pending[1].resolve(null);
      await start;
      await settle();
      expect([cmds(pending), state.playback.playing]).toEqual([["set_shuffle", "play_queue"], !wasPlaying]);
    });
  });
}

test("late, failed, and superseded Play/Pause presses during artist start behave cleanly", async () => {
  // Pause once queue has already gone out follows it
  await withDeferredCommands(async (pending) => {
    const current = row("press-late-current");
    state.applyPlayback({ queue: [current], queue_revision: 0, current_index: 0, current_uri: current.uri, playing: true, shuffle: false });
    const start = state.playCatalogueContext([{ tracks: [row("press-late")] }], "press-late", ["albums"], null, 0);
    expect([pending[0].command, pending[0].args.startPaused]).toEqual(["play_queue", false]);
    state.togglePlay();
    expect(pending).toHaveLength(1);
    pending[0].resolve(null);
    await start;
    await settle();
    expect(cmds(pending)).toEqual(["play_queue", "pause"]);
    pending[1].resolve(null);
    await settle();
    expect(state.playback.playing).toBe(false);
  });

  // Pause carried by a failed start pauses the playback already there
  await withDeferredCommands(async (pending) => {
    const current = row("press-failed-current");
    state.applyPlayback({ queue: [current], queue_revision: 0, current_index: 0, current_uri: current.uri, playing: true, shuffle: true });
    const start = state.playCatalogueContext([{ tracks: [row("press-failed")] }], "press-failed", ["albums"], null, 0).catch((e) => e);
    state.togglePlay();
    pending[0].resolve(null);
    await settle();
    expect(pending[1].args.startPaused).toBe(true);
    pending[1].reject(new Error("The device went away."));
    expect(await start).toBeInstanceOf(Error);
    await settle();
    expect(cmds(pending)).toEqual(["set_shuffle", "play_queue", "pause"]);
    pending[2].resolve(null);
    await settle();
    expect(state.playback.playing).toBe(false);
  });

  // Newer choice drops a waiting Play/Pause with the superseded start
  await withDeferredCommands(async (pending) => {
    const current = row("press-superseded-current");
    state.applyPlayback({ queue: [current], queue_revision: 0, current_index: 0, current_uri: current.uri, playing: true, shuffle: true });
    const start = state.playCatalogueContext([{ tracks: [row("press-superseded")] }], "press-superseded", ["albums"], null, 0);
    state.togglePlay();
    const replacement = state.api.playQueue([row("press-replacement")], 0, "playlist:press-replacement");
    pending[1].resolve(null);
    await replacement;
    pending[0].resolve(null);
    await start;
    await settle();
    expect(cmds(pending)).toEqual(["set_shuffle", "play_queue"]);
    expect([pending[1].args.context, pending[1].args.startPaused, state.playback.playing]).toEqual(["playlist:press-replacement", undefined, true]);
  });
});

test("waiting Next respects replacement playlists, pauses, failures, and ordered skip backlogs", async () => {
  // Waiting next cannot skip replacement playlist
  await withDeferredCommands(async (pending) => {
    const first = row("last");
    state.applyPlayback({ queue: [first], current_index: 0, current_uri: first.uri, queue_revision: 0 });
    const setup = state.playCatalogueContext([{ tracks: [first] }], "next-tail", ["albums"], 4, 0);
    pending[0].resolve(null);
    await setup;
    const next = state.api.next();
    const replacement = state.api.playQueue([row("replacement")], 0, "playlist:replacement");
    pending[2].resolve(null);
    await replacement;
    pending[1].resolve({ releases: [{ tracks: [row("old-tail")] }], next_offset: null });
    await next;
    expect(cmds(pending)).toEqual(["play_queue", "browse_artist_catalogue", "play_queue"]);
  });

  // Next from last loaded row after page arrives or fails, even with Pause pressed meanwhile
  for (const outcome of ["arrives", "fails"]) {
    await withDeferredCommands(async (pending) => {
      const id = `next-page-${outcome}`, last = row(`${id}-last`);
      state.applyPlayback({ queue: [last], queue_revision: 0, current_index: 0, current_uri: last.uri, playing: true });
      const setup = state.playCatalogueContext([{ tracks: [last] }], id, ["albums"], 4, 0);
      pending[0].resolve(null);
      await setup;
      state.ui.error = null;
      try {
        const next = state.api.next(), pause = state.api.pause();
        expect(cmds(pending)).toEqual(["play_queue", "browse_artist_catalogue", "pause"]);
        pending[2].resolve(null);
        await pause;
        if (outcome === "arrives") {
          pending[1].resolve({ releases: [{ tracks: [row(`${id}-page`)] }], next_offset: null });
          await settle();
          expect(pending[3].command).toBe("add_queue_batch");
          pending[3].resolve(null);
        } else {
          pending[1].reject(new Error("The network is unreachable."));
        }
        await settle();
        expect(pending.at(-1).command).toBe("next");
        pending.at(-1).resolve(null);
        await next;
        if (outcome === "fails") expect(state.ui.error).toContain("The network is unreachable.");
        else expect(state.ui.error).toBeNull();
      } finally {
        state.ui.error = null;
      }
    });
  }

  // Skips pressed while waiting are sent in order, then direct again once drained
  await withDeferredCommands(async (pending) => {
    const last = row("skip-order-last");
    state.applyPlayback({ queue: [last], queue_revision: 0, current_index: 0, current_uri: last.uri });
    const setup = state.playCatalogueContext([{ tracks: [last] }], "skip-order", ["albums"], 4, 0);
    pending[0].resolve(null);
    await setup;
    const presses = [state.api.next(), state.api.next(), state.api.previous()];
    expect(cmds(pending)).toEqual(["play_queue", "browse_artist_catalogue"]);
    pending[1].resolve({ releases: [{ tracks: [row("skip-order-a"), row("skip-order-b")] }], next_offset: null });
    await settle();
    pending[2].resolve(null);
    await settle();
    expect(cmds(pending)).toEqual(["play_queue", "browse_artist_catalogue", "add_queue_batch", "next", "next", "previous"]);
    for (const r of pending.slice(3)) r.resolve(null);
    await Promise.all(presses);
    const later = state.api.previous();
    expect([pending.at(-1).command, pending.length]).toEqual(["previous", 7]);
    pending.at(-1).resolve(null);
    await later;
  });
});

for (const selection of ["rejected device", "same device", "owned handoff"]) {
  test(`${selection} preserves the installed catalogue cursor and bounded tail read`, async () => {
    await withDeferredCommands(async (pending) => {
      const { tracks } = await installCatalogue(pending, "device-tail", 7, false, 12);
      const identity = state.playbackIdentity();
      const choose = state.api.selectOutput(selection === "same device" ? "local" : "phone").catch((e) => e);
      expect(state.playbackIdentity()).not.toBe(identity);
      if (selection === "rejected device") {
        pending[1].reject(new Error("device unavailable"));
        expect(await choose).toBeInstanceOf(Error);
      } else {
        if (selection === "owned handoff") {
          state.applyPlayback({ output_device_id: "phone", queue: tracks.map((t) => ({ ...t })), queue_revision: 0 });
        }
        pending[1].resolve(null);
        await choose;
      }
      state.applyPlayback({ current_index: 11, current_uri: tracks[11].uri });
      const first = state.maybeBackfillLazyQueue(), shared = state.maybeBackfillLazyQueue();
      expect(countCmd(pending, "browse_artist_catalogue")).toBe(1);
      expect(pending[2].args).toMatchObject({ id: "device-tail", offset: 7 });
      pending[2].resolve({ releases: [{ tracks: [row("device-tail-next")] }], next_offset: null });
      await settle();
      expect(countCmd(pending, "add_queue_batch")).toBe(1);
      expect(pending[3].args.tracks.map((t) => t.id)).toEqual(["device-tail-next"]);
      pending[3].resolve(null);
      await Promise.all([first, shared]);
    });
  });
}

for (const restore of ["none", "success", "refusal"]) {
  test(`a refused preview retains the catalogue tail after ${restore} restore`, async () => {
    await withDeferredCommands(async (pending) => {
      const { id, tracks } = await installCatalogue(pending, `preview-cat-${operationAccount}`);
      const lease = state.allocatePreviewLeaseId();
      const preview = state.api.previewTrackEdit(row("preview"), [], null, 0, lease).catch((e) => e);
      pending[1].reject(new Error("remote preview unavailable"));
      expect(await preview).toBeInstanceOf(Error);
      if (restore !== "none") {
        const restored = state.api.restorePreview(lease).catch((e) => e);
        if (restore === "refusal") pending[2].reject(new Error("no preview to restore"));
        else pending[2].resolve(null);
        await restored;
      }
      state.applyPlayback({ current_index: 11, current_uri: tracks[11].uri });
      const tail = state.maybeBackfillLazyQueue();
      const page = pending.at(-1);
      expect(page).toMatchObject({ command: "browse_artist_catalogue", args: { id, offset: 9 } });
      page.resolve({ releases: [{ tracks: [row("retained-preview-tail")] }], next_offset: null });
      await settle();
      const append = pending.at(-1);
      expect(append.command).toBe("add_queue_batch");
      expect(append.args.tracks[0].id).toBe("retained-preview-tail");
      append.resolve(null);
      await tail;
      expect(countCmd(pending, "browse_artist_catalogue")).toBe(1);
    });
  });
}

for (const failedUpdate of [false, true]) {
  test(`an accepted preview suppresses an in-flight tail until matching restore${failedUpdate ? " even after a refused update" : ""}`, async () => {
    await withDeferredCommands(async (pending) => {
      const { tracks } = await installCatalogue(pending, `preview-cat-${operationAccount}`, 9, true);
      const lease = state.allocatePreviewLeaseId();
      const preview = state.api.previewTrackEdit(row("preview"), [], null, 0, lease);
      pending[2].resolve(null);
      await preview;
      if (failedUpdate) {
        const update = state.api.previewTrackEdit(row("preview"), [], null, 100, lease).catch((e) => e);
        pending[3].reject(new Error("update refused"));
        expect(await update).toBeInstanceOf(Error);
      }
      pending[1].resolve({ releases: [{ tracks: [row("suspended-tail")] }], next_offset: null });
      await settle();
      await state.maybeBackfillLazyQueue();
      expect(countCmd(pending, "add_queue_batch")).toBe(0);
      const refusedRestore = state.api.restorePreview(lease).catch((e) => e);
      pending.at(-1).reject(new Error("restore refused"));
      expect(await refusedRestore).toBeInstanceOf(Error);
      await state.maybeBackfillLazyQueue();
      expect(countCmd(pending, "add_queue_batch")).toBe(0);
      state.applyPlayback({ queue: tracks, queue_revision: 0, current_index: 11, current_uri: tracks[11].uri });
      const restored = state.api.restorePreview(lease);
      pending.at(-1).resolve(null);
      await restored;
      await settle();
      expect(countCmd(pending, "browse_artist_catalogue")).toBe(1);
      const appends = pending.filter((r) => r.command === "add_queue_batch");
      expect([appends.length, appends[0].args.tracks[0].id]).toEqual([1, "suspended-tail"]);
      appends[0].resolve(null);
      await settle();
    });
  });
}

test("preview leases isolate stale restores, newer catalogue starts, and first-preview refusals", async () => {
  // Old preview restore cannot cancel newer catalogue start or resurrect its former tail
  await withDeferredCommands(async (pending) => {
    await installCatalogue(pending, `preview-cat-${operationAccount}`);
    const lease = state.allocatePreviewLeaseId();
    const preview = state.api.previewTrackEdit(row("preview"), [], null, 0, lease);
    pending[1].resolve(null);
    await preview;
    state.playback.shuffle = true;
    const tracks = rowsN("replacement-preview", 12);
    const newer = state.playCatalogueContext([{ tracks }], "replacement-preview", ["albums"], 5, 0);
    const staleRestore = state.api.restorePreview(lease);
    pending[3].resolve(null);
    await staleRestore;
    pending[2].resolve(null);
    await settle();
    expect(pending[4].command).toBe("play_queue");
    state.applyPlayback({ queue: tracks, queue_revision: 0, current_index: 11, current_uri: tracks[11].uri });
    pending[4].resolve(null);
    await newer;
    expect(pending[5]).toMatchObject({ command: "browse_artist_catalogue", args: { id: "replacement-preview", offset: 5 } });
    pending[5].resolve({ releases: [{ tracks: [row("replacement-tail")] }], next_offset: null });
    await settle();
    expect(pending[6]).toMatchObject({ command: "add_queue_batch", args: { context: "artist:replacement-preview" } });
    pending[6].resolve(null);
    await settle();
    expect(countCmd(pending, "browse_artist_catalogue")).toBe(1);
  });

  // Stale preview lease restore cannot release current preview's suspended tail
  await withDeferredCommands(async (pending) => {
    const { tracks } = await installCatalogue(pending, `preview-cat-${operationAccount}`);
    const oldLease = state.allocatePreviewLeaseId(), currentLease = state.allocatePreviewLeaseId();
    const first = state.api.previewTrackEdit(row("first-preview"), [], null, 0, oldLease);
    pending[1].resolve(null);
    await first;
    const current = state.api.previewTrackEdit(row("current-preview"), [], null, 0, currentLease);
    pending[2].resolve(null);
    await current;
    state.applyPlayback({ current_index: 11, current_uri: tracks[11].uri });
    const stale = state.api.restorePreview(oldLease);
    pending[3].resolve(null);
    await stale;
    await state.maybeBackfillLazyQueue();
    expect(countCmd(pending, "browse_artist_catalogue")).toBe(0);
    const restored = state.api.restorePreview(currentLease);
    pending[4].resolve(null);
    await restored;
    await settle();
    expect(pending[5].command).toBe("browse_artist_catalogue");
    pending[5].resolve({ releases: [{ tracks: [row("current-lease-tail")] }], next_offset: null });
    await settle();
    expect(pending[6].args.tracks[0].id).toBe("current-lease-tail");
    pending[6].resolve(null);
    await settle();
  });

  // First preview refusal lets already-running catalogue read drain once
  await withDeferredCommands(async (pending) => {
    await installCatalogue(pending, `preview-cat-${operationAccount}`, 9, true);
    const lease = state.allocatePreviewLeaseId();
    const preview = state.api.previewTrackEdit(row("preview"), [], null, 0, lease).catch((e) => e);
    pending[2].reject(new Error("preview refused"));
    expect(await preview).toBeInstanceOf(Error);
    pending[1].resolve({ releases: [{ tracks: [row("resumed-in-flight-tail")] }], next_offset: null });
    await settle();
    const appends = pending.filter((r) => r.command === "add_queue_batch");
    expect([appends.length, appends[0].args.tracks[0].id]).toEqual([1, "resumed-in-flight-tail"]);
    appends[0].resolve(null);
    await settle();
    await state.maybeBackfillLazyQueue();
    expect([countCmd(pending, "browse_artist_catalogue"), countCmd(pending, "add_queue_batch")]).toEqual([1, 1]);
  });
});

test("independent app preferences keep their own IPC confirmations when full snapshots arrive out of order", async () => {
  const { playback_backend, start_minimized, spotify_listening_enabled } = state.appSettings;
  try {
    await withDeferredCommands(async (pending) => {
      const initial = { playback_backend: "builtin", start_minimized: false, spotify_listening_enabled: true };
      Object.assign(state.appSettings, initial);
      const backend = state.api.setPlaybackBackend("soloist");
      const listening = state.api.setSpotifyListeningEnabled(false);
      const minimized = state.api.setStartMinimized(true);

      pending[2].resolve({ ...initial, start_minimized: true });
      await minimized;
      expect(state.appSettings.start_minimized).toBe(true);

      const afterBackend = { ...initial, start_minimized: true, playback_backend: "soloist" };
      pending[1].resolve({ settings: { ...afterBackend, spotify_listening_enabled: false }, apply_error: null });
      await listening;
      expect(state.appSettings.playback_backend).toBe("builtin");
      expect(state.appSettings.spotify_listening_enabled).toBe(false);

      pending[0].resolve({ settings: afterBackend, soloist: { enabled: true } });
      await backend;
      expect(state.appSettings).toMatchObject({
        playback_backend: "soloist", start_minimized: true, spotify_listening_enabled: false,
      });

      const backToBuiltIn = state.api.setPlaybackBackend("builtin");
      const failedToggle = state.api.setStartMinimized(false).catch((e) => e);
      pending[4].reject(new Error("Start minimized could not be saved"));
      expect(await failedToggle).toBeInstanceOf(Error);
      pending[3].resolve({
        settings: { ...afterBackend, playback_backend: "builtin", spotify_listening_enabled: false },
        soloist: { enabled: false },
      });
      await backToBuiltIn;
      expect(state.appSettings).toMatchObject({ playback_backend: "builtin", start_minimized: true });
    });
  } finally {
    Object.assign(state.appSettings, { playback_backend, start_minimized, spotify_listening_enabled });
  }
});

test("a saved listening preference stays visible on uncertain live apply, before the next write settles", async () => {
  const initial = state.appSettings.spotify_listening_enabled;
  try {
    await withDeferredCommands(async (pending) => {
      state.appSettings.spotify_listening_enabled = false;
      const first = state.api.setSpotifyListeningEnabled(true).catch((e) => e);
      const next = state.api.setSpotifyListeningEnabled(false);

      expect(pending).toHaveLength(1);
      pending[0].resolve({ settings: { spotify_listening_enabled: true }, apply_error: "Live application could not be confirmed" });
      expect(await first).toBeInstanceOf(Error);
      expect(state.appSettings.spotify_listening_enabled).toBe(true);

      await settle();
      pending[1].resolve({ settings: { spotify_listening_enabled: false }, apply_error: null });
      await next;
      expect(state.appSettings.spotify_listening_enabled).toBe(false);
    });
  } finally {
    state.appSettings.spotify_listening_enabled = initial;
  }
});

test("two-tier queue priority_count is reactive and queue API commands pass exact payloads", async () => {
  const rows = [row("q-cur"), row("q-p0"), row("q-bg0")];
  state.applyPlayback({
    queue: rows,
    queue_revision: 950,
    upcoming: [1, 2],
    priority_count: 1,
    order_revision: 950,
    current_index: 0,
  });
  const priorityCount = watch(() => state.playback.priority_count);
  try {
    expect(priorityCount.seen.at(-1)).toBe(1);
    state.applyPlayback({ upcoming: [2], priority_count: 0, order_revision: 951 });
    $.flush();
    expect(priorityCount.seen.at(-1)).toBe(0);
  } finally {
    priorityCount.stop();
  }

  await withDeferredCommands(async (pending) => {
    const t0 = row("pn-0"), t1 = row("pn-1");
    const c1 = state.api.playNext(t0, "search");
    const c2 = state.api.playNextBatch([t0, t1], "album:a");
    const c3 = state.api.moveUpcoming(2, 0, true);
    const c4 = state.api.removeQueueBatch([1, 3]);
    const c5 = state.api.clearUpcoming(true);
    const c6 = state.api.clearUpcoming(false);
    expect(pending.map((p) => [p.command, p.args])).toEqual([
      ["play_next", { track: t0, context: "search" }],
      ["play_next_batch", { tracks: [t0, t1], context: "album:a" }],
      ["move_upcoming", { from: 2, to: 0, targetPriority: true }],
      ["remove_queue_batch", { indices: [1, 3] }],
      ["clear_upcoming", { priorityOnly: true }],
      ["clear_upcoming", { priorityOnly: false }],
    ]);
    for (const p of pending) p.resolve();
    await Promise.all([c1, c2, c3, c4, c5, c6]);
  });
});
