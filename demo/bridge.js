/* =====================================================================
   THE DEMO'S SHELL

   What the Tauri shell and the playback engine are to the app, played in
   the page: the commands the app sends answered from demo/library.js, and
   the events it listens for sent back the way the shell sends them. The
   app itself is unchanged; demo/tauri.js hands it this instead of IPC.

   Playback is a clock, not audio: a track "plays" by its position moving,
   ends, and the next one starts. Edits to a playlist's rows (order, skips,
   adding and removing songs) are kept until the page reloads. What needs a
   Spotify account (likes, search, renaming and deleting, devices) answers
   that it is not part of the demo.
   ===================================================================== */
import { ME, OPENING, playlists, tree, liked, followedArtists, canvasFor, creditsFor } from "./library.js";

/** The answer to a write the demo does not make. */
const NOT_IN_DEMO = "That needs a Spotify account, so it's not in this demo.";

/* ---- Events --------------------------------------------------------- */

const listeners = new Map();

/** Subscribe to a shell event; the answer unsubscribes. */
export function listen(event, handler) {
  let set = listeners.get(event);
  if (!set) listeners.set(event, (set = new Set()));
  set.add(handler);
  return () => set.delete(handler);
}

/* Payloads are copied as IPC copies them: the app may write into what it
   is given, and must never be writing into the demo's own data. */
const copy = (value) => structuredClone(value);

function emit(event, payload) {
  for (const handler of [...(listeners.get(event) ?? [])]) handler({ event, id: 0, payload: copy(payload) });
}

/* ---- The library ---------------------------------------------------- */

const lists = new Map(playlists.map((list) => [list.summary.id, {
  summary: { ...list.summary },
  rows: list.rows.map((row) => ({ ...row })),
  excluded: new Set(),
  revision: 0,
}]));

function detailOf(id) {
  const list = lists.get(id);
  if (!list) return null;
  return {
    ...list.summary,
    snapshot_id: `${list.summary.snapshot_id}-${list.revision}`,
    tracks: list.rows,
    tracks_total: list.rows.length,
    rows_complete: true,
    membership_fresh: true,
    excluded_track_ids: [...list.excluded],
  };
}

/** A playlist's rows changed: the shell refreshes the detail and the summary. */
function changed(id) {
  const list = lists.get(id);
  list.revision += 1;
  list.summary.tracks_total = list.rows.length;
  list.summary.cover_urls = [...new Set(list.rows.map((row) => row.cover_url))].slice(0, 4);
  emit("playlist", detailOf(id));
  emit("playlist_summary", list.summary);
}

/** Every track the demo knows, by uri. */
const known = new Map();
for (const list of lists.values()) for (const row of list.rows) known.set(row.uri, row);
const likedUris = new Set(liked.map((track) => track.uri));

/* ---- Playback ------------------------------------------------------- */

const engine = {
  queue: OPENING.rows.map((row) => ({ ...row, context: `playlist:${OPENING.summary.id}` })),
  index: 0,
  playing: true,
  /** Position at `at` (performance.now()); it moves while playing. */
  base: 64_000,
  at: performance.now(),
  volume: 72,
  shuffle: false,
  repeat: "off",
  speed: 1,
  preload: "",
  /** The shuffled play order of the rows after the current one. */
  bag: [],
  priority: [],
  priorityRows: new Set(),
  anchor: null,
  queueRevision: 1,
  orderRevision: 1,
  sentQueue: 0,
  sentOrder: 0,
  lastOrder: "",
};

const position = () =>
  Math.min(duration(), engine.base + (engine.playing ? (performance.now() - engine.at) * engine.speed : 0));
const current = () => engine.queue[engine.index] ?? null;
const duration = () => current()?.duration_ms ?? 0;

function setPosition(ms) {
  engine.base = Math.max(0, ms);
  engine.at = performance.now();
}

/** Whether automatic playback reaches a row: a playlist's skips are passed over. */
function eligible(index) {
  const row = engine.queue[index];
  if (!row || row.unavailable) return false;
  const context = row.context ?? "";
  if (!context.startsWith("playlist:")) return true;
  return !lists.get(context.slice("playlist:".length))?.excluded.has(row.id);
}

function reshuffle() {
  const rest = engine.queue.map((_, i) => i).filter((i) => i !== engine.index && !engine.priorityRows.has(i));
  for (let i = rest.length - 1; i > 0; i--) {
    const j = Math.floor(Math.random() * (i + 1));
    [rest[i], rest[j]] = [rest[j], rest[i]];
  }
  engine.bag = rest;
}

/** The rows automatic playback will reach, in order, the current one excluded. */
function upcomingWithPriority() {
  const prio = engine.priority.filter((i) => i !== engine.index && eligible(i));
  const out = [...prio];
  if (engine.shuffle) {
    for (const i of engine.bag) if (!engine.priorityRows.has(i) && eligible(i)) out.push(i);
    return { order: out, priorityCount: prio.length };
  }
  const start = Math.min(engine.anchor ?? (engine.index + 1), engine.queue.length);
  for (let i = start; i < engine.queue.length; i++) if (!engine.priorityRows.has(i) && eligible(i)) out.push(i);
  if (engine.repeat === "context") for (let i = 0; i < start; i++) if (!engine.priorityRows.has(i) && eligible(i)) out.push(i);
  return { order: out, priorityCount: prio.length };
}

function upcoming() {
  return upcomingWithPriority().order;
}

function snapshot() {
  const { order, priorityCount } = upcomingWithPriority();
  const orderKey = `${priorityCount}:${order.join(",")}`;
  if (orderKey !== engine.lastOrder) {
    engine.lastOrder = orderKey;
    engine.orderRevision += 1;
  }
  const row = current();
  return {
    ready: true,
    auth_state: "ready",
    auth_url: "",
    username: ME,
    playing: engine.playing,
    buffering: false,
    preview: false,
    output_device_id: "",
    output_device_name: "",
    position_ms: Math.round(position()),
    duration_ms: duration(),
    volume: engine.volume,
    shuffle: engine.shuffle,
    repeat: engine.repeat,
    playback_speed: engine.speed,
    audible_playback_speed: engine.speed,
    current_index: row ? engine.index : -1,
    current_uri: row?.uri ?? null,
    context: row?.context ?? "",
    preload_uri: engine.preload,
    error: "",
    queue: engine.queue,
    queue_revision: engine.queueRevision,
    upcoming: order,
    priority_count: priorityCount,
    order_revision: engine.orderRevision,
  };
}

/** The full state, with the queue and the order only when they moved. */
function emitState() {
  const state = snapshot();
  if (engine.sentQueue === engine.queueRevision) delete state.queue;
  if (engine.sentOrder === engine.orderRevision) delete state.upcoming;
  engine.sentQueue = engine.queueRevision;
  engine.sentOrder = engine.orderRevision;
  emit("state", state);
  schedule();
}

let playlistInstall = null;
function queueChanged() {
  engine.queueRevision += 1;
  playlistInstall = null;
}

/* The track's end, and the gapless fetch-ahead thirty seconds before it,
   as timers rather than a tick: nothing runs between them. */
let endTimer = 0;
let preloadTimer = 0;
function schedule() {
  clearTimeout(endTimer);
  clearTimeout(preloadTimer);
  if (!engine.playing || !current()) return;
  const left = (duration() - position()) / engine.speed;
  endTimer = setTimeout(trackEnded, Math.max(0, left));
  const next = upcoming()[0];
  if (next != null && !engine.preload) {
    preloadTimer = setTimeout(() => {
      engine.preload = engine.queue[next]?.uri ?? "";
      emitState();
    }, Math.max(0, left - 30_000 / engine.speed));
  }
}

function load(index) {
  if (engine.priorityRows.has(index)) {
    if (engine.anchor == null && !engine.priorityRows.has(engine.index)) engine.anchor = engine.index + 1;
    engine.priority = engine.priority.filter((i) => i !== index);
  } else {
    engine.anchor = null;
  }
  engine.index = index;
  engine.preload = "";
  setPosition(0);
  if (engine.shuffle) engine.bag = engine.bag.filter((i) => i !== index);
}

function trackEnded() {
  if (engine.repeat === "track") {
    setPosition(0);
  } else {
    const next = upcoming()[0];
    if (next == null) {
      engine.playing = false;
      setPosition(0);
    } else load(next);
  }
  emitState();
}

function skip(step) {
  if (!engine.queue.length) return;
  if (step < 0) {
    // As players do: Previous restarts a track that has been playing a while.
    if (position() > 3000) setPosition(0);
    else load(Math.max(0, engine.index - 1));
  } else {
    const next = upcoming()[0];
    if (next != null) load(next);
    else load((engine.index + 1) % engine.queue.length);
  }
  engine.playing = true;
}

function startQueue(index, automaticStart) {
  let start = Number(index) || 0;
  if (engine.shuffle) {
    engine.index = start;
    reshuffle();
  }
  if (automaticStart) {
    if (engine.shuffle) start = engine.bag.find(eligible) ?? start;
    else start = engine.queue.findIndex((_, i) => i >= start && eligible(i));
  }
  engine.playing = !!engine.queue[start];
  if (engine.playing) load(start);
  emitState();
}

/* ---- Commands ------------------------------------------------------- */

const settings = {
  animated_canvas: true,
  devices_enabled: false,
  spotify_listening_enabled: true,
  freshness_shuffle: false,
  audio_output_device: null,
  remember_device_volume: false,
};

const refuse = () => Promise.reject(NOT_IN_DEMO);

const commands = {
  get_state: () => ({
    playback: snapshot(),
    playlists: [...lists.values()].map((list) => list.summary),
    playlist_tree: tree,
    library_fresh: true,
    settings,
    me_id: ME,
  }),

  /* Reads */
  browse_playlist: ({ id }) => detailOf(id) ?? Promise.reject("This playlist isn't in the demo."),
  browse_liked_songs: () => ({ tracks: liked, next_cursor: null }),
  browse_playlist_recommendations: () => ({ tracks: [] }),
  browse_canvas: ({ id }) => {
    const url = canvasFor(id);
    return url ? { url: new URL(url, document.baseURI).href, type: "video_looping" } : null;
  },
  browse_track_credits: ({ id }) => creditsFor(id) ?? Promise.reject("No credits for this track."),
  browse_track_lyrics: ({ id }) => {
    const uri = id?.startsWith("spotify:track:") ? id : `spotify:track:${id}`;
    const track = known.get(uri);
    const duration = track?.duration_ms ?? 210_000;
    const verses = [
      "Late-night signal drifting through the glass",
      "Watching every silver headlight pass",
      "All the quiet rooms begin to hum",
      "Counting every beat before it comes",
      "♪",
      "Leave the static fading on the floor",
      "Every chorus opens up a door",
      "Golden weather waiting past the bend",
      "Spin the record back and start again",
      "♪",
      "Hold the shimmer while the colours bloom",
      "Soft reflection filling up the room",
      "Nothing left to chase beyond the sound",
      "Just the gentle rhythm coming round",
    ];
    const start = Math.min(8_000, Math.round(duration * 0.04));
    const end = Math.max(start + 10_000, Math.round(duration * 0.88));
    const step = Math.round((end - start) / verses.length);
    return {
      sync_type: "LINE_SYNCED",
      provider: "Musixmatch",
      is_rtl: false,
      lines: verses.map((words, index) => ({ start_time_ms: start + index * step, words })),
    };
  },
  get_track_playlists: ({ uri }) => {
    const refs = likedUris.has(uri) ? [{ id: "liked", name: "Liked Songs" }] : [];
    for (const list of lists.values()) {
      if (list.rows.some((row) => row.uri === uri)) refs.push({ id: list.summary.id, name: list.summary.name });
    }
    return refs;
  },
  browse_followed_artists: () => followedArtists,
  browse_saved_shows: () => [],
  hydrate_library_covers: () => [],
  get_track_edit: () => null,
  personal_api_status: () => ({
    client_id: "", connected: false, account_id: null,
    devices_authorized: false, authorization_pending: false, error: null,
  }),
  get_cache_stats: () => ({ entries: 0, bytes: 0 }),
  list_audio_output_devices: () => [{ id: "Default output", name: "Default output", is_default: true }],
  search: () => ({ top: null, tracks: [], albums: [], artists: [], playlists: [], shows: [], episodes: [] }),

  /* Playback */
  play: () => {
    if (!current()) return null;
    setPosition(position());
    engine.playing = true;
    emitState();
    return null;
  },
  pause: () => {
    setPosition(position());
    engine.playing = false;
    emitState();
    return null;
  },
  next: () => (skip(1), emitState(), null),
  previous: () => (skip(-1), emitState(), null),
  seek: ({ positionMs }) => {
    setPosition(Math.min(duration(), Number(positionMs) || 0));
    emitState();
    return null;
  },
  set_volume: ({ percent }) => {
    engine.volume = Math.max(0, Math.min(100, Math.round(Number(percent) || 0)));
    emit("state", { volume: engine.volume });
    return null;
  },
  set_shuffle: ({ enabled }) => {
    engine.shuffle = Boolean(enabled);
    if (engine.shuffle) reshuffle();
    engine.preload = "";
    emitState();
    return null;
  },
  set_repeat: ({ mode }) => {
    engine.repeat = ["off", "context", "track"].includes(mode) ? mode : "off";
    emitState();
    return null;
  },
  set_playback_speed: ({ speed }) => {
    setPosition(position());
    engine.speed = Math.max(0.5, Math.min(4, Number(speed) || 1));
    emitState();
    return null;
  },
  play_queue: ({ queue, index, context, automaticStart }) => {
    engine.queue = (queue ?? []).map((row) => ({ ...row, context: row.context || context || "" }));
    engine.priority = [];
    engine.priorityRows = new Set();
    engine.anchor = null;
    queueChanged();
    startQueue(index, automaticStart);
    return null;
  },
  play_playlist_row: ({ selection, index, context }) => {
    if (selection.reuse) {
      if (!playlistInstall || playlistInstall.context !== context ||
        selection.reuse.install !== playlistInstall.receipt.install ||
        selection.reuse.revision !== engine.queueRevision) return null;
      startQueue(index, false);
    } else {
      commands.play_queue({ queue: selection.rows, index, context });
      playlistInstall = { context, receipt: { install: crypto.randomUUID(), revision: engine.queueRevision } };
    }
    return { receipt: playlistInstall.receipt, queue_revision: engine.queueRevision };
  },
  play_queue_index: ({ index }) => {
    if (!engine.queue[index]) return null;
    load(index);
    engine.playing = true;
    emitState();
    return null;
  },
  add_queue: ({ track, context }) => {
    const idx = engine.queue.length;
    engine.queue = [...engine.queue, { ...track, context: track.context || context || "" }];
    engine.priorityRows.add(idx);
    engine.priority.push(idx);
    queueChanged();
    emitState();
    return null;
  },
  add_queue_batch: ({ tracks, context, background }) => {
    const start = engine.queue.length;
    engine.queue = [...engine.queue, ...(tracks ?? []).map((track) => ({ ...track, context: track.context || context || "" }))];
    for (let i = start; i < engine.queue.length; i++) {
      if (background) {
        if (engine.shuffle) engine.bag.splice(Math.floor(Math.random() * (engine.bag.length + 1)), 0, i);
      } else {
        engine.priorityRows.add(i);
        engine.priority.push(i);
      }
    }
    queueChanged();
    emitState();
    return null;
  },
  play_next: ({ track, context }) => {
    const idx = engine.queue.length;
    engine.queue = [...engine.queue, { ...track, context: track.context || context || "" }];
    engine.priorityRows.add(idx);
    engine.priority.unshift(idx);
    queueChanged();
    emitState();
    return null;
  },
  play_next_batch: ({ tracks, context }) => {
    const start = engine.queue.length;
    engine.queue = [...engine.queue, ...(tracks ?? []).map((track) => ({ ...track, context: track.context || context || "" }))];
    for (let i = engine.queue.length - 1; i >= start; i--) {
      engine.priorityRows.add(i);
      engine.priority.unshift(i);
    }
    queueChanged();
    emitState();
    return null;
  },
  remove_queue: ({ index }) => commands.remove_queue_batch({ indices: [index] }),
  remove_queue_batch: ({ indices }) => {
    const drop = new Set((indices ?? []).filter((i) => i !== engine.index && engine.queue[i]));
    if (!drop.size) return null;
    const sorted = [...drop].sort((a, b) => a - b);
    const remap = (i) => {
      if (drop.has(i)) return -1;
      let shift = 0;
      for (const r of sorted) if (r < i) shift++;
      return i - shift;
    };
    engine.queue = engine.queue.filter((_, i) => !drop.has(i));
    engine.index = remap(engine.index);
    engine.bag = engine.bag.map(remap).filter((i) => i >= 0);
    engine.priority = engine.priority.map(remap).filter((i) => i >= 0);
    engine.priorityRows = new Set([...engine.priorityRows].map(remap).filter((i) => i >= 0));
    if (engine.anchor != null) {
      let shift = 0;
      for (const r of sorted) if (r < engine.anchor) shift++;
      engine.anchor = Math.max(0, Math.min(engine.queue.length, engine.anchor - shift));
    }
    queueChanged();
    emitState();
    return null;
  },
  move_queue: ({ from, to }) => {
    const rows = [...engine.queue];
    if (!rows[from] || to < 0 || to >= rows.length) return null;
    const remap = (i) => (i === from ? to : from < i && to >= i ? i - 1 : from > i && to <= i ? i + 1 : i);
    const [row] = rows.splice(from, 1);
    rows.splice(to, 0, row);
    engine.queue = rows;
    engine.index = remap(engine.index);
    engine.bag = engine.bag.map(remap);
    engine.priority = engine.priority.map(remap);
    engine.priorityRows = new Set([...engine.priorityRows].map(remap));
    if (engine.anchor != null) {
      if (from < engine.anchor && to >= engine.anchor) engine.anchor -= 1;
      else if (from >= engine.anchor && to < engine.anchor) engine.anchor += 1;
    }
    queueChanged();
    emitState();
    return null;
  },
  move_upcoming: ({ from, to, targetPriority }) => {
    const { order, priorityCount } = upcomingWithPriority();
    if (from < 0 || from >= order.length || to < 0 || to >= order.length) return null;
    const moved = order[from];
    const fromP = from < priorityCount;
    const toP = targetPriority != null ? Boolean(targetPriority) : to < priorityCount;
    if (fromP && toP) {
      const pf = engine.priority.indexOf(moved), pt = engine.priority.indexOf(order[Math.min(to, priorityCount - 1)]);
      if (pf >= 0 && pt >= 0) engine.priority.splice(pt, 0, engine.priority.splice(pf, 1)[0]);
      emitState();
    } else if (!fromP && toP) {
      engine.bag = engine.bag.filter((i) => i !== moved);
      engine.priorityRows.add(moved);
      if (to < priorityCount) engine.priority.splice(engine.priority.indexOf(order[to]), 0, moved);
      else engine.priority.push(moved);
      emitState();
    } else if (fromP && !toP) {
      engine.priority = engine.priority.filter((i) => i !== moved);
      engine.priorityRows.delete(moved);
      const bg = order.slice(priorityCount);
      const slot = Math.max(0, to - Math.max(0, priorityCount - 1));
      if (engine.shuffle) {
        const at = slot < bg.length ? engine.bag.indexOf(bg[slot]) : engine.bag.length;
        engine.bag.splice(at >= 0 ? at : engine.bag.length, 0, moved);
        emitState();
      } else if (bg.length) {
        const dest = slot < bg.length
          ? (moved < bg[slot] ? bg[slot] - 1 : bg[slot])
          : (moved < bg[bg.length - 1] ? bg[bg.length - 1] : bg[bg.length - 1] + 1);
        commands.move_queue({ from: moved, to: dest });
      } else emitState();
    } else if (engine.shuffle) {
      const sf = engine.bag.indexOf(moved), st = engine.bag.indexOf(order[to]);
      if (sf >= 0 && st >= 0) engine.bag.splice(st, 0, engine.bag.splice(sf, 1)[0]);
      emitState();
    } else {
      const target = order[to];
      const adj = moved < target ? target - 1 : target;
      commands.move_queue({ from: moved, to: from < to ? adj + 1 : adj });
    }
    return null;
  },
  clear_upcoming: ({ priorityOnly }) => {
    if (priorityOnly) return commands.remove_queue_batch({ indices: [...engine.priority] });
    const drop = new Set(engine.priority);
    if (engine.shuffle) for (const i of engine.bag) drop.add(i);
    else {
      const start = Math.min(engine.anchor ?? (engine.index + 1), engine.queue.length);
      for (let i = start; i < engine.queue.length; i++) drop.add(i);
      if (engine.repeat === "context") for (let i = 0; i < start; i++) drop.add(i);
    }
    drop.delete(engine.index);
    commands.remove_queue_batch({ indices: [...drop] });
    engine.anchor = null;
    emitState();
    return null;
  },

  /* A playlist's rows, kept until the page reloads */
  set_playlist_track_excluded: ({ playlistId, trackId, excluded }) => {
    const list = lists.get(playlistId);
    if (!list) return null;
    if (excluded) list.excluded.add(trackId);
    else list.excluded.delete(trackId);
    changed(playlistId);
    emitState();
    return null;
  },
  reorder_playlist_tracks: ({ id, from, to, rowCount }) => {
    const list = lists.get(id);
    if (!list || rowCount !== list.rows.length || !list.rows[from] || to < 0 || to >= list.rows.length) {
      return Promise.reject("The playlist changed. Reload it and try again.");
    }
    const [row] = list.rows.splice(from, 1);
    list.rows.splice(to, 0, row);
    changed(id);
    return null;
  },
  add_playlist_tracks: ({ id, uris }) => {
    const list = lists.get(id);
    if (!list) return refuse();
    for (const uri of uris ?? []) {
      const track = known.get(uri);
      if (track && !list.rows.some((row) => row.uri === uri)) list.rows.push({ ...track, added_at: Date.now() });
    }
    changed(id);
    emit("memberships_changed", { saved_tracks: false });
    return null;
  },
  remove_playlist_tracks: ({ id, uris }) => {
    const list = lists.get(id);
    if (!list) return refuse();
    const gone = new Set(uris ?? []);
    list.rows = list.rows.filter((row) => !gone.has(row.uri));
    changed(id);
    emit("memberships_changed", { saved_tracks: false });
    return null;
  },
  touch_playlist: () => null,
  touch_playlist_activity: () => null,
  set_window_visible: () => null,

  /* The account's own: not in the demo */
  create_playlist: refuse,
  rename_playlist: refuse,
  delete_playlist: refuse,
  follow_playlist: refuse,
  create_folder: refuse,
  rename_folder: refuse,
  delete_folder: refuse,
  move_library_item: refuse,
  personal_api_set_saved: refuse,
  personal_api_configure: refuse,
  personal_api_authorize: refuse,
  select_output: refuse,
  set_freshness_shuffle: refuse,
  set_audio_output_device: refuse,
  set_remember_device_volume: refuse,
  login: refuse,
  logout: refuse,
};

// The opening track is already playing: its end is due.
schedule();

/** The app's `invoke`: an answer, or a rejection with a readable reason. */
export async function invoke(command, args = {}) {
  const handler = commands[command];
  if (!handler) {
    if (import.meta.env.DEV) console.warn("[demo] unanswered command", command, args);
    return null;
  }
  const answer = await handler(args);
  return answer == null ? answer : copy(answer);
}
