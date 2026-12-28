/* ------------------------------------------------------------------ */
/* App state — updated ONLY by Tauri events + command responses.       */
/* All command wrappers use the exact Tauri contract names.            */
/* ------------------------------------------------------------------ */
import { invoke, convertFileSrc } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { openUrl } from "@tauri-apps/plugin-opener";
import { parseSpotifyLink } from "./spotify-link.js";
import { findFolder, insertFirst, moveItem, removeFolder, removePlaylist, renameFolder } from "./library-tree.js";
import { createCanvasLookups } from "./canvas.js";
import { createLruCache, createSerialQueue } from "./cache.js";
import { decodeTrackWaveform } from "./track-waveform.js";

/* ---------------- Navigation ---------------- */

export const route = $state({ name: "library", id: null, param: null });

const HISTORY_MAX = 50;
const history = $state({ entries: [{ name: "library", id: null, param: null }], cursor: 0 });
let navigationGuard = null;

/** Install a synchronous route-leave guard; returned cleanup removes only itself. */
export function setNavigationGuard(guard) {
  navigationGuard = typeof guard === "function" ? guard : null;
  const installed = navigationGuard;
  return () => { if (navigationGuard === installed) navigationGuard = null; };
}

function navigationAllowed(entry, action) {
  return !navigationGuard || navigationGuard(entry, action) !== false;
}

export const canGoBack = () => history.cursor > 0;
export const canGoForward = () => history.cursor < history.entries.length - 1;

const ARTIST_COLLECTIONS = new Set(["fans-also-like", "appears-on", "artist-playlists", "discovered-on"]);
export const isCollectionRoute = (name) => name === "made-for-you" || ARTIST_COLLECTIONS.has(name);

export function detailSlot(name) {
  if (name === "artist" || name === "discography" || ARTIST_COLLECTIONS.has(name)) return "artist";
  return name === "playlist" || name === "radio" || name === "album" ? name : null;
}

const DETAIL_MEMORY_AGE_MS = 6 * 60 * 60 * 1000;
const albumMemory = createLruCache({ max: 30, maxAgeMs: DETAIL_MEMORY_AGE_MS });
const artistMemory = createLruCache({ max: 15, maxAgeMs: DETAIL_MEMORY_AGE_MS });
const artistNameHints = createLruCache({ max: HISTORY_MAX });
const cataloguePageCache = createLruCache({ max: 64 });
const creditsCache = createLruCache({ max: 128 });
const lyricsCache = createLruCache({ max: 128 });
const likedFirstPage = createLruCache({ max: 1, maxAgeMs: 30_000 });
const playlistRecommendationsCache = createLruCache({ max: 64 });
/** Kept artist payload shown immediately on revisit while background refresh runs. */
let artistAwaitingRefresh = null;

function clearStaleDetail(entry) {
  const slot = detailSlot(entry.name);
  if (slot === "artist") {
    const sameArtist = detailSlot(route.name) === slot && route.id === entry.id;
    if (!sameArtist) detail.artist = artistAwaitingRefresh = artistMemory.get(entry.id) ?? null;
  } else if (slot) {
    detail[slot] = slot === "album" ? albumMemory.get(entry.id) ?? null : null;
  }
  detail.error = "";
  detail.playlistMembershipUnavailable = false;
}

function applyEntry(entry) {
  clearStaleDetail(entry);
  route.name = entry.name;
  route.id = entry.id;
  route.param = entry.param ?? null;
}

export function navigate(name, id = null, param = null) {
  const current = history.entries[history.cursor];
  if (current && current.name === name && current.id === id && current.param === param) return;
  if (!presentationShows(name, id) || !navigationAllowed({ name, id, param }, "navigate")) return;
  history.entries.splice(history.cursor + 1);
  history.entries.push({ name, id, param });
  if (history.entries.length > HISTORY_MAX) history.entries.shift();
  history.cursor = history.entries.length - 1;
  applyEntry({ name, id, param });
}

export function goBack() {
  if (!canGoBack() || !navigationAllowed(history.entries[history.cursor - 1], "back")) return;
  applyEntry(history.entries[--history.cursor]);
}

export function goForward() {
  if (!canGoForward() || !navigationAllowed(history.entries[history.cursor + 1], "forward")) return;
  applyEntry(history.entries[++history.cursor]);
}

export function navigateArtist(id, name) {
  const artistId = typeof id === "string" ? id.trim() : "";
  if (!artistId) return;
  const hint = typeof name === "string" ? name.trim() : "";
  if (hint) artistNameHints.set(artistId, hint);
  navigate("artist", artistId);
}

export function artistNameHint(id) {
  const key = typeof id === "string" ? id.trim() : "";
  return (key && artistNameHints.peek(key)) || "";
}

const INSPECTOR_KEY = "sr.now-playing-open";
function readNowPlayingOpen() {
  try { return localStorage.getItem(INSPECTOR_KEY) === "1"; }
  catch { return false; }
}

/** UI shell state; `ui.error` is for frontend-initiated failures (separate from `playback.error`). */
export const ui = $state({
  searchFocusTick: 0,
  nowPlayingOpen: readNowPlayingOpen(),
  immersive: false,
  paneWidth: 0,
  windowFocused: true,
  error: null,
});

export function setNowPlayingOpen(open) {
  ui.nowPlayingOpen = !!open;
  try { localStorage.setItem(INSPECTOR_KEY, ui.nowPlayingOpen ? "1" : "0"); }
  catch { /* storage unavailable */ }
}

export const appSettings = $state({
  animated_canvas: true,
  devices_enabled: true,
  spotify_listening_enabled: true,
  playback_backend: "builtin",
  freshness_shuffle: false,
  audio_output_device: null,
  remember_device_volume: false,
});
export const settingsState = $state({ loaded: false });

export const pageTitle = $state({ route: "", text: "" });
export function setPageTitle(text) {
  pageTitle.route = `${route.name}\u0000${route.id ?? ""}`;
  pageTitle.text = text ?? "";
}

const trackEditor = $state({ tracks: {} });
const trackEditorKeys = [];
const trackEditorKey = (trackId, playlistId) => JSON.stringify([String(trackId ?? ""), playlistId || null]);

export function getTrackEditorTrack(trackId, playlistId = null) {
  return trackEditor.tracks[trackEditorKey(trackId, playlistId)] ?? null;
}

export function openTrackEditor(track, playlistId = null) {
  if (!track?.id) return;
  const sourcePlaylist = playlistId || null;
  const key = trackEditorKey(track.id, sourcePlaylist);
  trackEditor.tracks[key] = { ...track };
  const oldIndex = trackEditorKeys.indexOf(key);
  if (oldIndex >= 0) trackEditorKeys.splice(oldIndex, 1);
  trackEditorKeys.push(key);
  while (trackEditorKeys.length > HISTORY_MAX) delete trackEditor.tracks[trackEditorKeys.shift()];
  navigate("track-editor", track.id, sourcePlaylist);
}

const appSettingsWrites = new Map();
let bootSettingsOverrides = new Set();

function applyInitialAppSettings(settings) {
  if (!settings || typeof settings !== "object") return;
  for (const [field, value] of Object.entries(settings)) {
    if (!bootSettingsOverrides.has(field)) appSettings[field] = value;
  }
  bootSettingsOverrides = null;
  settingsState.loaded = true;
}

function mutateAppSettings(field, command, args) {
  let queue = appSettingsWrites.get(field);
  if (!queue) appSettingsWrites.set(field, queue = createSerialQueue());
  return queue.run(async () => {
    const result = await invoke(command, args);
    // The full snapshot can predate an independent write. Only this field was confirmed.
    const settings = result.settings ?? result;
    appSettings[field] = settings[field];
    bootSettingsOverrides?.add(field);
    return result;
  });
}

export function focusSearch() {
  if (route.name !== "search") navigate("search");
  ui.searchFocusTick += 1;
}

/* ---------------- Playback ---------------- */

/** Engine playback snapshot; `queue` and `upcoming` are `$state.raw` to avoid proxying 10k rows. */
class PlaybackState {
  ready = $state(false);
  auth_state = $state(null);
  auth_url = $state(null);
  playing = $state(false);
  buffering = $state(false);
  output_device_id = $state("");
  output_device_name = $state("");
  username = $state(null);
  position_ms = $state(0);
  duration_ms = $state(0);
  volume = $state(100);
  shuffle = $state(false);
  repeat = $state("off");
  playback_speed = $state(1);
  audible_playback_speed = $state(1);
  current_index = $state(-1);
  current_uri = $state(null);
  context = $state("");
  queue = $state.raw([]);
  queue_revision = $state(0);
  order_revision = $state(0);
  upcoming = $state.raw([]);
  priority_count = $state(0);
  preload_uri = $state("");
  error = $state(null);
}
export const playback = new PlaybackState();

const PLAYBACK_FIELDS = new Set([
  "ready", "auth_state", "auth_url", "playing", "buffering", "output_device_id",
  "output_device_name", "username", "position_ms", "duration_ms", "volume", "shuffle",
  "repeat", "playback_speed", "audible_playback_speed", "current_index", "current_uri",
  "context", "queue_revision", "order_revision", "priority_count", "preload_uri", "error",
]);

export function isPlayingSource(context) {
  return Boolean(context && playback.current_uri && playback.context === context);
}

let playingRequestGeneration = 0;
let playingAuthorityGeneration = 0;
let seekRequestGeneration = 0;
let queueEditGeneration = 0;
let seekAuthorityGeneration = 0;
let volumeRequestGeneration = 0;
let volumeAuthorityGeneration = 0;
let volumePendingGeneration = null;
let confirmedVolume = playback.volume;

let playbackIdentityGeneration = $state(0);
export const playbackIdentity = () => playbackIdentityGeneration;

const lazyQueue = { generation: 0, source: null, cursor: null, retryAfter: 0, suspendedLease: null };
const QUEUE_BACKFILL_LOW_WATER = 8;
let lazyBackfillPromise = null;
let skipGeneration = 0;

function clearLazyQueue(keepSource = false) {
  lazyQueue.generation += 1;
  if (keepSource) return;
  lazyQueue.source = null;
  lazyQueue.cursor = null;
  lazyQueue.retryAfter = 0;
  lazyQueue.suspendedLease = null;
  lazyBackfillPromise = null;
}

function beginPlayback(keepLazySource = false, { skip = false } = {}) {
  clearLazyQueue(keepLazySource);
  if (!skip) skipGeneration += 1;
  playbackIdentityGeneration += 1;
  return lazyQueue.generation;
}

/** Label only rows that already carry a different context; engine fills empty contexts. */
function contextTrack(track, context) {
  const source = String(context ?? "").trim();
  if (!source || !track || !track.context || track.context === source) return track;
  return { ...track, context: source };
}

function contextTracks(tracks, context) {
  const source = String(context ?? "").trim();
  if (!source) return tracks;
  const rows = tracks ?? [];
  if (!rows.some((track) => track?.context && track.context !== source)) return rows;
  return rows.map((track) => contextTrack(track, source));
}

/** Immutable playlist row projection paired with its native reuse receipt. */
export class PlaylistRowQueue {
  #held = $state.raw(null);

  constructor(rows, context, getOccurrences = null) {
    this.rows = rows;
    this.context = context;
    this.getOccurrences = getOccurrences;
    this.epoch = sessionEpoch();
  }

  get installed() {
    return this.#held !== null && this.epoch === sessionEpoch() &&
      this.#held.session === dataReadGeneration && this.#held.output === playback.output_device_id &&
      this.#held.queue_revision === playback.queue_revision;
  }

  async play(index, options = undefined) {
    if (this.epoch !== sessionEpoch() || !this.rows[index]) return false;
    const choice = beginPlayback();
    const sessionGen = dataReadGeneration;
    const output = playback.output_device_id;
    const automaticStart = Boolean(options?.automaticStart);
    const forceShuffle = Boolean(options?.forceShuffle);
    const edits = queueEditGeneration, playing = playingRequestGeneration, seek = seekRequestGeneration;
    const ownsChoice = () => choice === lazyQueue.generation && this.epoch === sessionEpoch() &&
      sessionGen === dataReadGeneration && output === playback.output_device_id;
    const send = (selection, occurrences = null) =>
      invoke("play_playlist_row", {
        selection,
        index,
        context: this.context,
        ...(automaticStart ? { automaticStart: true } : {}),
        ...(forceShuffle ? { forceShuffle: true } : {}),
        ...(occurrences ? { occurrences } : {}),
      });
    let answer;
    if (!forceShuffle && (!automaticStart || output) && this.#held && this.#held.session === sessionGen && this.#held.output === output) {
      answer = await send({ reuse: this.#held.receipt });
      if (!answer && (!ownsChoice() || edits !== queueEditGeneration ||
        playing !== playingRequestGeneration || seek !== seekRequestGeneration)) return false;
    }
    if (!answer) answer = await send({ rows: contextTracks(this.rows, this.context) }, output ? null : this.getOccurrences?.());
    if (!answer) throw new Error("Playlist playback did not acknowledge its queue.");
    if (ownsChoice()) this.#held = answer.receipt ? { ...answer, session: sessionGen, output } : null;
    return true;
  }
}

const contextForQueueSource = (source) => (source?.kind === "catalogue" && source.id ? `artist:${source.id}` : "");
const catalogueTracks = (releases) => (releases ?? []).flatMap((release) => release?.tracks ?? []);

async function startLazyQueue(tracks, source, cursor, index = 0, generation, startPaused = false) {
  if (!tracks?.length) throw new Error("No playable tracks were returned.");
  const context = contextForQueueSource(source);
  await invoke("play_queue", { queue: contextTracks(tracks, context), index, context, startPaused });
  if (generation !== lazyQueue.generation) return;
  lazyQueue.source = cursor == null ? null : source;
  lazyQueue.cursor = cursor;
  backfillLazyQueue(false).catch(() => {});
}

export function loadCataloguePage(id, releaseTypes = ["albums", "singles"], offset = 0, limit = 4) {
  const epoch = searchSessionEpoch;
  const key = `${id}:${releaseTypes.join(",")}:${offset}:${limit}`;
  return cataloguePageCache.load(key, () =>
    api.browseArtistCatalogue(id, releaseTypes, offset, limit).then((page) => {
      if (epoch !== searchSessionEpoch) throw new Error("The Spotify session changed.");
      return page;
    }),
  );
}

let pendingStart = null;

export function playCatalogueContext(releases, id, releaseTypes, nextOffset, index) {
  const generation = beginPlayback();
  const pending = { generation, settled: null, startPaused: false, queueSent: false, landed: false };
  pendingStart = pending;
  const start = (async () => {
    try {
      if (playback.shuffle) await invoke("set_shuffle", { enabled: false });
      if (generation !== lazyQueue.generation) return;
      pending.queueSent = true;
      await startLazyQueue(
        catalogueTracks(releases),
        { kind: "catalogue", id, releaseTypes: [...releaseTypes] },
        nextOffset,
        index,
        generation,
        pending.startPaused,
      );
      pending.landed = true;
    } finally {
      if (pendingStart === pending) pendingStart = null;
    }
  })();
  pending.settled = start.then(() => {}, () => {});
  return start;
}

async function backfillLazyQueue(force = false) {
  const { source, cursor } = lazyQueue;
  if (!source || cursor == null || lazyQueue.suspendedLease !== null) return;
  if (!force && (performance.now() < lazyQueue.retryAfter || playback.current_index < 0 || playback.queue.length - playback.current_index > QUEUE_BACKFILL_LOW_WATER)) return;
  if (lazyBackfillPromise) return lazyBackfillPromise;
  const request = (async () => {
    try {
      const page = await loadCataloguePage(source.id, source.releaseTypes, cursor);
      if (source !== lazyQueue.source || lazyQueue.suspendedLease !== null) return;
      const tracks = catalogueTracks(page?.releases);
      if (tracks.length) {
        const context = contextForQueueSource(source);
        await invoke("add_queue_batch", { tracks: contextTracks(tracks, context), context, background: true });
      }
      if (source !== lazyQueue.source) return;
      lazyQueue.retryAfter = 0;
      lazyQueue.cursor = page?.next_offset ?? null;
      if (lazyQueue.cursor == null) lazyQueue.source = null;
    } catch (error) {
      if (source === lazyQueue.source) lazyQueue.retryAfter = performance.now() + 5000;
      throw error;
    } finally {
      if (lazyBackfillPromise === request) lazyBackfillPromise = null;
    }
  })();
  lazyBackfillPromise = request;
  return request;
}

function resumeLazyQueue(source, previewLeaseId) {
  if (source !== lazyQueue.source || lazyQueue.suspendedLease?.id !== previewLeaseId) return;
  lazyQueue.suspendedLease = null;
  (lazyBackfillPromise ?? Promise.resolve()).then(() => {
    if (source === lazyQueue.source) return backfillLazyQueue(false);
  }).catch(() => {});
}

export const maybeBackfillLazyQueue = () => backfillLazyQueue(false);

export const session = $state({ username: null, error: null, authPending: false, accountEpoch: 0 });
export const presentation = $state({ name: null });

function presentedIdentity(payload) {
  return presentation.name && payload?.username ? { ...payload, username: presentation.name } : payload;
}

function presentationShows(name, id) {
  if (!presentation.name) return true;
  if (name === "liked") return false;
  return !(name === "profile" && (!id || id === session.username));
}

/* ---------------- Playhead projection ---------------- */

const playhead = $state({ base_ms: 0, at: 0, now: 0, epoch: 0, heartbeat: 0, visible: true });
let playheadTimer = null;
let playheadSeen = true;

function effectivePlaybackSpeed() {
  const speed = Number(playback.audible_playback_speed);
  return Number.isFinite(speed) && speed > 0 ? speed : 1;
}

function projectPositionAt(now) {
  const elapsed = playback.playing && !playback.buffering ? Math.max(0, now - playhead.at) * effectivePlaybackSpeed() : 0;
  const projected = playhead.base_ms + elapsed;
  return playback.duration_ms > 0 ? Math.min(projected, playback.duration_ms) : projected;
}

function schedulePlayheadTick() {
  if (!playheadSeen || !playback.playing || playback.buffering) { stopPlayheadTicker(); return; }
  const now = performance.now();
  const pos = projectPositionAt(now);
  if (playback.duration_ms > 0 && pos >= playback.duration_ms) { stopPlayheadTicker(); return; }
  const remainder = pos % 1000;
  const delay = Math.max(16, Math.ceil((remainder === 0 ? 1000 : 1000 - remainder) / effectivePlaybackSpeed()) + 2);
  playheadTimer = setTimeout(() => {
    playheadTimer = null;
    playhead.now = performance.now();
    schedulePlayheadTick();
  }, delay);
}

function startPlayheadTicker(reschedule = false) {
  if (playheadTimer !== null) {
    if (!reschedule) return;
    clearTimeout(playheadTimer);
    playheadTimer = null;
  }
  playhead.now = performance.now();
  schedulePlayheadTick();
}

function stopPlayheadTicker() {
  if (playheadTimer === null) return;
  clearTimeout(playheadTimer);
  playheadTimer = null;
}

function syncPlayheadTicker(reschedule = false) {
  if (playheadSeen && playback.playing && !playback.buffering) startPlayheadTicker(reschedule);
  else stopPlayheadTicker();
}

export function setPlayheadVisible(visible) {
  const seen = !!visible;
  if (seen === playheadSeen) return;
  playheadSeen = seen;
  playhead.visible = seen;
  if (seen) anchorPlayhead(currentPositionMs());
  syncPlayheadTicker(true);
}

export const playheadVisible = () => playhead.visible;
export const playheadEpoch = () => playhead.epoch;
export const playheadHeartbeat = () => playhead.heartbeat;

function anchorPlayhead(ms, { heartbeat = false } = {}) {
  const t = performance.now();
  playhead.base_ms = ms;
  playhead.at = t;
  playhead.now = t;
  playhead.heartbeat += 1;
  if (!heartbeat) playhead.epoch += 1;
}

export const currentPositionMs = () => projectPositionAt(performance.now());
export const positionMs = () => projectPositionAt(Math.max(playhead.now, performance.now()));

/* ---------------- Central O(1) audio-cache marks ---------------- */

const cachedTrackIds = new Set();
const uncachedTrackIds = new Set();
let cacheResetActive = false;
let cacheMarksVersion = 0;
let cacheMarkTick = $state(0);

/** O(1) reactive check for whether a track is in the local audio cache. */
export function isCached(track) {
  cacheMarkTick;
  const id = track?.id;
  if (!id || presentation.name || appSettings.playback_backend === "soloist") return false;
  if (cachedTrackIds.has(id)) return true;
  if (uncachedTrackIds.has(id)) return false;
  return !cacheResetActive && !!track.cached;
}

function applyCacheDelta({ reset = false, uncached = null, cached = null }) {
  let changed = false;
  if (reset && (!cacheResetActive || cachedTrackIds.size || uncachedTrackIds.size)) {
    cacheResetActive = true;
    cachedTrackIds.clear();
    uncachedTrackIds.clear();
    changed = true;
  }
  if (uncached?.length) {
    for (const id of uncached) {
      if (!id || uncachedTrackIds.has(id)) continue;
      cachedTrackIds.delete(id);
      uncachedTrackIds.add(id);
      changed = true;
    }
  }
  if (cached?.length) {
    for (const id of cached) {
      if (!id || cachedTrackIds.has(id)) continue;
      uncachedTrackIds.delete(id);
      cachedTrackIds.add(id);
      changed = true;
    }
  }
  if (changed) cacheMarkTick = ++cacheMarksVersion;
}

export function sessionInvoke(command, args) {
  const epoch = searchSessionEpoch;
  return invoke(command, args).then((value) => {
    if (epoch !== searchSessionEpoch) throw new Error("The Spotify session changed.");
    return value;
  });
}

function dataRead(command, args) {
  const generation = dataReadGeneration;
  return sessionInvoke(command, args).then((value) => {
    if (generation !== dataReadGeneration) throw new Error("Spotify disconnected while reading.");
    return value;
  });
}

let queueRevision = null;
let orderRevision = null;
const namedQueueRevision = (value) => {
  const r = Number(value);
  return Number.isSafeInteger(r) && r > 0 ? r : null;
};

export function applyPlayback(payload) {
  if (!payload) return;
  payload = presentedIdentity(payload);
  if (("output_device_id" in payload && payload.output_device_id !== playback.output_device_id)
    || ("current_index" in payload && payload.current_index !== playback.current_index)
    || ("current_uri" in payload && payload.current_uri !== playback.current_uri)
    || ("context" in payload && payload.context !== playback.context)) playbackIdentityGeneration += 1;
  if ("position_ms" in payload || "playing" in payload || "buffering" in payload
    || "current_uri" in payload || "current_index" in payload
    || "output_device_id" in payload || "audible_playback_speed" in payload) {
    seekAuthorityGeneration += 1;
  }
  const rateBoundaryPosition =
    !("position_ms" in payload) && "audible_playback_speed" in payload &&
    payload.audible_playback_speed !== playback.audible_playback_speed
      ? currentPositionMs()
      : null;
  const clockBoundaryChanged =
    ("playing" in payload && payload.playing !== playback.playing) ||
    ("buffering" in payload && payload.buffering !== playback.buffering) ||
    ("audible_playback_speed" in payload && payload.audible_playback_speed !== playback.audible_playback_speed) ||
    ("duration_ms" in payload && payload.duration_ms !== playback.duration_ms) ||
    ("current_uri" in payload && payload.current_uri !== playback.current_uri) ||
    ("current_index" in payload && payload.current_index !== playback.current_index);
  if ("playing" in payload) playingAuthorityGeneration += 1;
  if ("volume" in payload) {
    volumeAuthorityGeneration += 1;
    confirmedVolume = payload.volume;
  }
  const loggedOut = observeSearchSession(payload);
  if ("output_device_id" in payload && payload.output_device_id !== playback.output_device_id) {
    queueRevision = null;
    orderRevision = null;
  }
  const incomingQueue = "queue" in payload ? payload.queue : null;
  const incomingRevision = namedQueueRevision(payload.queue_revision);
  const queueHeld = incomingQueue === null || (queueRevision !== null && incomingRevision === queueRevision);
  const incomingOrder = "upcoming" in payload ? payload.upcoming : null;
  const incomingOrderRevision = namedQueueRevision(payload.order_revision);
  const orderHeld = incomingOrder === null || (orderRevision !== null && incomingOrderRevision === orderRevision);
  for (const key of Object.keys(payload)) {
    if (!PLAYBACK_FIELDS.has(key)) continue;
    if (key === "volume" && volumePendingGeneration !== null) continue;
    playback[key] = payload[key];
  }
  if (loggedOut) {
    playback.username = null;
    session.username = null;
  } else if (payload.username != null) {
    session.username = payload.username;
    hydratePersonalizedDiscovery(payload.username);
  }
  const anchored = "position_ms" in payload || rateBoundaryPosition !== null;
  if ("position_ms" in payload) anchorPlayhead(payload.position_ms, { heartbeat: !clockBoundaryChanged });
  else if (rateBoundaryPosition !== null) anchorPlayhead(rateBoundaryPosition);
  syncPlayheadTicker(anchored || clockBoundaryChanged);
  if (!queueHeld) {
    playback.queue = incomingQueue;
    queueRevision = incomingRevision;
  }
  if (!orderHeld) {
    playback.upcoming = incomingOrder;
    orderRevision = incomingOrderRevision;
  }
  const hasReset = payload.cache_marks_reset === true;
  const uncached = Array.isArray(payload.uncached_ids) && payload.uncached_ids.length ? payload.uncached_ids : null;
  let cached = Array.isArray(payload.cached_ids) && payload.cached_ids.length ? [...payload.cached_ids] : null;
  if (!queueHeld) {
    for (const track of incomingQueue) {
      if (track.cached && track.id) (cached ??= []).push(track.id);
    }
  }
  if (hasReset || uncached || cached) applyCacheDelta({ reset: hasReset, uncached, cached });
  maybeStartDeferredSearch();
}

export function applySession(payload) {
  if (!payload) return;
  payload = presentedIdentity(payload);
  const loggedOut = observeSearchSession(payload);
  if (payload.auth_state != null) playback.auth_state = payload.auth_state;
  if (loggedOut) {
    session.username = null;
    playback.username = null;
  } else if (payload.username != null) {
    session.username = payload.username;
    playback.username = payload.username;
    hydratePersonalizedDiscovery(payload.username);
  }
  if (Object.prototype.hasOwnProperty.call(payload, "error")) session.error = payload.error;
  maybeStartDeferredSearch();
}

export const isLoggedOut = () => LOGGED_OUT_AUTH_STATES.has(playback.auth_state);

/* ---------------- Browse data ---------------- */

export const library = $state([]);
export const libraryState = $state({ loaded: false, fresh: false, tree: [] });
let libraryAuthorityGeneration = 0;

const libraryCoverRequests = new Map();
let libraryCoverQueue = [];
let libraryCoverRunning = false;

export const sessionEpoch = () => searchSessionEpoch;

export function hydrateLibraryCovers(ids) {
  if (!isSearchReady()) return Promise.resolve([]);
  const epoch = searchSessionEpoch;
  const wanted = new Set(ids);
  const requests = [];
  for (const row of library) {
    if (!wanted.has(row.id) || row.cover_url || row.cover_urls?.length) continue;
    let request = libraryCoverRequests.get(row.id);
    if (request?.epoch !== epoch || performance.now() - request.answeredAt >= 300_000) {
      let resolve, reject;
      const promise = new Promise((yes, no) => { resolve = yes; reject = no; });
      request = { id: row.id, epoch, promise, resolve, reject, answeredAt: Infinity };
      libraryCoverRequests.set(row.id, request);
      libraryCoverQueue.push(request);
    }
    requests.push(request.promise);
  }
  if (!libraryCoverRunning && libraryCoverQueue.length) {
    libraryCoverRunning = true;
    queueMicrotask(drainLibraryCovers);
  }
  return Promise.all(requests);
}

async function drainLibraryCovers() {
  try {
    while (libraryCoverQueue.length) {
      const batch = libraryCoverQueue.splice(0, 32);
      const epoch = batch[0].epoch;
      if (epoch !== searchSessionEpoch) {
        for (const request of batch) request.resolve(null);
        continue;
      }
      try {
        const summaries = await invoke("hydrate_library_covers", { ids: batch.map((r) => r.id) });
        if (epoch === searchSessionEpoch) {
          const byId = new Map((summaries ?? []).map((s) => [s.id, s]));
          for (const row of library) {
            const summary = byId.get(row.id);
            if (!summary) continue;
            if (!row.cover_url && summary.cover_url) row.cover_url = summary.cover_url;
            if (!row.cover_urls?.length && summary.cover_urls?.length) row.cover_urls = summary.cover_urls;
          }
        }
        for (const request of batch) {
          request.answeredAt = performance.now();
          request.resolve(null);
        }
      } catch (error) {
        for (const request of batch) {
          if (libraryCoverRequests.get(request.id) === request) libraryCoverRequests.delete(request.id);
          request.reject(error);
        }
      }
    }
  } finally {
    libraryCoverRunning = false;
  }
}

class DetailPayloads {
  playlist = $state.raw(null);
  playlistMembershipUnavailable = $state(false);
  radio = $state.raw(null);
  album = $state.raw(null);
  artist = $state.raw(null);
  error = $state("");
}
export const detail = new DetailPayloads();

let browseSeq = 0;
let verifiedPlaylist = null;

export function loadDetail(name = route.name, id = route.id) {
  const seq = ++browseSeq;
  const epoch = searchSessionEpoch;
  if (!id) return;
  const slot = detailSlot(name);
  const heldPlaylist = slot === "playlist" ? detail.playlist : null;
  if (slot === "album" && detail.album && detail.album === albumMemory.peek(id)) return;
  if (slot === "artist" && detail.artist?.id === id && detail.artist !== artistAwaitingRefresh) return;
  detail.error = "";
  if (slot === "playlist") detail.playlistMembershipUnavailable = false;
  const settle = (key) => (payload) => {
    if (epoch !== searchSessionEpoch) return;
    if (payload && key === "album") albumMemory.set(id, payload);
    if (payload && key === "artist") {
      const kept = artistMemory.peek(id);
      if (kept && JSON.stringify(kept) === JSON.stringify(payload)) payload = kept;
      artistMemory.set(id, payload);
    }
    if (seq !== browseSeq) return;
    if (key === "playlist") {
      if (detail.playlist?.id === id && (detail.playlist !== heldPlaylist || detail.playlist.membership_fresh === true)) return;
      if (payload && verifiedPlaylist?.seq === seq && verifiedPlaylist.id === id
        && verifiedPlaylist.snapshot_id === payload.snapshot_id) {
        payload = { ...payload, membership_fresh: true };
      }
      if (payload?.membership_fresh === true) detail.playlistMembershipUnavailable = false;
    }
    if (key === "artist") artistAwaitingRefresh = null;
    detail[key] = payload ?? null;
  };
  const fail = (reason) => {
    if (seq === browseSeq && epoch === searchSessionEpoch) detail.error = String(reason || "Could not load page.");
  };
  if (slot === "playlist") api.browsePlaylist(id).then(settle(slot)).catch(fail);
  else if (slot === "radio") api.browseRadio(id).then(settle(slot)).catch(fail);
  else if (slot === "album") api.browseAlbum(id).then(settle(slot)).catch(fail);
  else if (slot === "artist") api.browseArtist(id).then(settle(slot)).catch(fail);
}

export const retryDetail = () => loadDetail(route.name, route.id);

const playlistRefreshRequests = new Set();

function notifyPlaylistRefresh(id, update) {
  for (const request of playlistRefreshRequests) {
    if (request.id === id) request.receive(update);
  }
}

// A cache miss returns fresh rows directly. On a cache hit, await the refresh
// result, which may only vouch for the cached rows without sending them again.
function refreshPlaylist(id, signal) {
  return new Promise((resolve, reject) => {
    if (signal.aborted) { resolve(null); return; }
    let cached, update;
    const finish = (settle, value) => {
      clearTimeout(timeout);
      playlistRefreshRequests.delete(request);
      signal.removeEventListener("abort", cancel);
      cached = update = null;
      settle(value);
    };
    const fail = (error) => finish(reject, error);
    const accept = (page) => finish(resolve, page);
    const cancel = () => accept(null);
    const reconcile = () => {
      if (!cached || !update) return;
      if (update.page) accept(update.page);
      else if (update.unavailable) fail(new Error("Spotify could not verify the playlist order."));
      else if (update.snapshot === cached.snapshot_id) accept({ ...cached, membership_fresh: true });
    };
    const request = { id, receive(result) { update = result; reconcile(); } };
    const timeout = setTimeout(() => fail(new Error("The playlist refresh did not finish.")), 30_000);
    playlistRefreshRequests.add(request);
    signal.addEventListener("abort", cancel, { once: true });
    api.browsePlaylist(id).then((page) => {
      if (!playlistRefreshRequests.has(request)) return;
      if (page?.id !== id || !Array.isArray(page.tracks)) {
        fail(new Error("Spotify did not return the playlist order."));
      } else if (page.membership_fresh === true) {
        accept(page);
      } else {
        cached = page;
        reconcile();
      }
    }, (error) => { if (playlistRefreshRequests.has(request)) fail(error); });
  });
}

/* ---------------- Followed artists ---------------- */

export const followed = $state({ artists: [], loaded: false, loading: false, error: "" });
let followedGeneration = 0;

export function loadFollowedArtists({ force = false } = {}) {
  if (followed.loading || (!force && (followed.loaded || followed.error))) return;
  const generation = ++followedGeneration;
  followed.loading = true;
  followed.error = "";
  api.browseFollowedArtists()
    .then((artists) => {
      if (generation !== followedGeneration) return;
      followed.artists = Array.isArray(artists) ? artists.filter((e) => e?.id) : [];
      followed.loaded = true;
    })
    .catch((reason) => {
      if (generation === followedGeneration) followed.error = String(reason || "Could not load your followed artists.");
    })
    .finally(() => {
      if (generation === followedGeneration) followed.loading = false;
    });
}

export const search = $state({ query: "", results: null, submitted: false, busy: false, error: null, link: null });

export const nowSaved = $state({ refs: [] });
let savedSeq = 0;

export function invalidateSavedIn() {
  savedSeq += 1;
  nowSaved.refs = [];
}

export async function lookupSavedIn(uri) {
  const seq = ++savedSeq;
  if (!uri?.startsWith("spotify:track:")) { nowSaved.refs = []; return; }
  try {
    const refs = await api.getTrackPlaylists(uri);
    if (seq === savedSeq) nowSaved.refs = refs ?? [];
  } catch {
    if (seq === savedSeq) nowSaved.refs = [];
  }
}

/* ---------------- Credits ---------------- */

export const credits = $state({ open: false, loading: false, track: null, data: null, error: null });
export const trackCredits = $state({ id: null, loading: false, data: null, error: null });
let creditsSeq = 0;
let panelCreditsSeq = 0;

function readTrackCredits(id) {
  const epoch = searchSessionEpoch;
  return creditsCache.load(id, () =>
    api.browseTrackCredits(id).then((data) => {
      if (epoch !== searchSessionEpoch) throw new Error("The Spotify session changed.");
      return data ?? null;
    }),
  );
}

function loadCreditsInto(target, id, bumpSeq, isCurrent) {
  const seq = bumpSeq();
  target.error = null;
  const cached = creditsCache.get(id);
  if (cached !== undefined) {
    target.data = cached;
    target.loading = false;
    return;
  }
  target.data = null;
  target.loading = true;
  readTrackCredits(id)
    .then((data) => {
      if (!isCurrent(seq)) return;
      target.data = data ?? null;
      target.loading = false;
    })
    .catch((error) => {
      if (!isCurrent(seq)) return;
      target.loading = false;
      target.error = String(error || "Could not load credits.");
    });
}

export function loadTrackCredits(track) {
  const id = track?.id?.trim?.() ?? "";
  if (!id) {
    panelCreditsSeq += 1;
    Object.assign(trackCredits, { id: null, loading: false, data: null, error: null });
    return;
  }
  if (trackCredits.id === id && (trackCredits.data || trackCredits.loading)) return;
  trackCredits.id = id;
  loadCreditsInto(trackCredits, id, () => ++panelCreditsSeq, (s) => s === panelCreditsSeq);
}

/* ---------------- Lyrics ---------------- */

export const trackLyrics = $state({ id: null, loading: false, loaded: false, data: null, error: null });
let lyricsSeq = 0;

function readTrackLyrics(id) {
  const epoch = searchSessionEpoch;
  return lyricsCache.load(id, () =>
    api.browseTrackLyrics(id).then((data) => {
      if (epoch !== searchSessionEpoch) throw new Error("The Spotify session changed.");
      return data ?? null;
    }),
  );
}

export function loadTrackLyrics(track, { force = false } = {}) {
  const id = track?.id?.trim?.() ?? "";
  if (!id || !track?.uri?.startsWith("spotify:track:")) {
    lyricsSeq += 1;
    Object.assign(trackLyrics, { id: null, loading: false, loaded: false, data: null, error: null });
    return;
  }
  if (force) lyricsCache.delete(id);
  if (!force && trackLyrics.id === id && (trackLyrics.loading || (trackLyrics.loaded && !trackLyrics.error))) return;
  const seq = ++lyricsSeq;
  trackLyrics.id = id;
  trackLyrics.error = null;
  const cached = lyricsCache.get(id);
  if (cached !== undefined) {
    trackLyrics.data = cached;
    trackLyrics.loading = false;
    trackLyrics.loaded = true;
    return;
  }
  trackLyrics.data = null;
  trackLyrics.loading = true;
  trackLyrics.loaded = false;
  readTrackLyrics(id)
    .then((data) => {
      if (seq !== lyricsSeq) return;
      trackLyrics.data = data ?? null;
      trackLyrics.loading = false;
      trackLyrics.loaded = true;
    })
    .catch((error) => {
      if (seq !== lyricsSeq) return;
      trackLyrics.loading = false;
      trackLyrics.loaded = false;
      trackLyrics.error = String(error || "Could not load lyrics.");
    });
}

export function openCredits(track) {
  const id = track?.id?.trim?.() ?? "";
  credits.open = true;
  credits.track = track ?? null;
  if (!id) {
    creditsSeq += 1;
    Object.assign(credits, { loading: false, data: null, error: "Credits are unavailable for this track." });
    return;
  }
  loadCreditsInto(credits, id, () => ++creditsSeq, (s) => s === creditsSeq);
}

export function closeCredits() {
  creditsSeq += 1;
  Object.assign(credits, { open: false, loading: false, track: null, data: null, error: null });
}

/* ---------------- Search & session transitions ---------------- */

const SEARCH_LIMIT = 10;
const SEARCH_DEBOUNCE_MS = 220;
const SEARCH_WAITING_MESSAGE = "Search is waiting for Spotify to connect.";
const SEARCH_FAILURE_MESSAGE = "Search could not load. Try again.";

let searchTimer = null;
let searchSessionEpoch = 0;
let dataReadGeneration = 0;
let activeSearch = null;
const LOGGED_OUT_AUTH_STATES = new Set(["logged_out", "needs_login"]);
let observedSearchSession = { known: false, authState: null, username: "", loggedOut: false };

const linkKey = (link) => (link?.kind ? `${link.kind}:${link.id}` : null);

function resetSearchForSession() {
  clearTimeout(searchTimer);
  searchTimer = null;
  activeSearch = null;
  Object.assign(search, { query: "", results: null, submitted: false, busy: false, error: null, link: null });
}

const sessionCaches = [
  albumMemory, artistMemory, cataloguePageCache, creditsCache, lyricsCache, likedFirstPage, playlistRecommendationsCache,
];
const disconnectCaches = [cataloguePageCache, likedFirstPage, playlistRecommendationsCache];

function observeSearchSession(payload) {
  if (!payload) return false;
  const hasAuthState = Object.prototype.hasOwnProperty.call(payload, "auth_state");
  const hasUsername = Object.prototype.hasOwnProperty.call(payload, "username");
  const authState = hasAuthState ? payload.auth_state ?? null : observedSearchSession.authState;
  const rawUsername = hasUsername ? String(payload.username ?? "").trim() : observedSearchSession.username;
  const loggedOut = hasAuthState
    ? LOGGED_OUT_AUTH_STATES.has(authState)
    : hasUsername
      ? !rawUsername && !!observedSearchSession.username
      : observedSearchSession.loggedOut;
  const username = loggedOut ? "" : rawUsername || observedSearchSession.username;
  const previous = observedSearchSession;

  if (previous.known) {
    if (previous.authState === "ready" && hasAuthState && authState !== "ready") {
      dataReadGeneration += 1;
      browseSeq += 1;
      for (const cache of disconnectCaches) cache.dropPending();
      if (detail.playlist?.membership_fresh) detail.playlist = { ...detail.playlist, membership_fresh: false };
      detail.playlistMembershipUnavailable = false;
    }
    const actualLogout = loggedOut && !previous.loggedOut && (!!previous.username || previous.authState === "ready");
    const accountTransition = !!username && !!previous.username && username !== previous.username;
    if (actualLogout || accountTransition) {
      session.accountEpoch = ++searchSessionEpoch;
      playbackIdentityGeneration += 1;
      resetSearchForSession();
      resetPersonalizedDiscoveryForSession();
      for (const cache of sessionCaches) cache.clear();
      canvasLookups.forget();
      libraryCoverRequests.clear();
      for (const request of libraryCoverQueue) request.resolve(null);
      libraryCoverQueue = [];
      followedGeneration++;
      Object.assign(followed, { artists: [], loaded: false, loading: false, error: "" });
      invalidateSavedIn();
      clearLazyQueue();
      skipGeneration += 1;
      artistAwaitingRefresh = null;
      panelCreditsSeq += 1;
      Object.assign(trackCredits, { id: null, loading: false, data: null, error: null });
      lyricsSeq += 1;
      Object.assign(trackLyrics, { id: null, loading: false, loaded: false, data: null, error: null });
      closeCredits();
      ui.error = null;
      browseSeq += 1;
      Object.assign(detail, { playlist: null, radio: null, album: null, artist: null, error: "" });
      library.length = 0;
      Object.assign(libraryState, { loaded: false, fresh: false, tree: [] });
      treeEditQueue.reset();
      history.entries = [{ name: "library", id: null, param: null }];
      history.cursor = 0;
      applyEntry(history.entries[0]);
    }
  }

  observedSearchSession = { known: true, authState, username, loggedOut };
  if (authState === "ready" && previous.authState !== "ready" && route.id) {
    const key = detailSlot(route.name);
    if (key && (!detail[key] || (key === "playlist" && detail.playlist.membership_fresh === false))) {
      const epoch = searchSessionEpoch;
      queueMicrotask(() => {
        if (epoch === searchSessionEpoch && playback.auth_state === "ready") loadDetail();
      });
    }
  }
  return loggedOut;
}

const isSearchReady = () => playback.ready === true && playback.auth_state === "ready";
const searchErrorMessage = (reason) =>
  (typeof reason === "string" && reason.trim()) ? reason : (reason?.message || SEARCH_FAILURE_MESSAGE);

function runSearch(entry) {
  if (entry !== activeSearch || entry.epoch !== searchSessionEpoch) return;
  if (!isSearchReady()) {
    entry.state = "deferred";
    search.busy = false;
    search.error = SEARCH_WAITING_MESSAGE;
    return;
  }
  if (entry.state === "running") {
    search.busy = true;
    search.error = null;
    return;
  }

  entry.state = "running";
  search.busy = true;
  search.error = null;

  let promise;
  try {
    const link = parseSpotifyLink(entry.q);
    promise = link?.kind === "track"
      ? api.browseTrack(link.id).then((track) => {
        if (track?.id !== link.id || track.uri !== `spotify:track:${link.id}`) {
          throw new Error("Spotify couldn't resolve this song. Check the link and try again.");
        }
        return { tracks: [track], albums: [], artists: [], playlists: [], top: { ...track, kind: "track" } };
      })
      : api.search(entry.q);
  } catch (reason) {
    promise = Promise.reject(reason);
  }

  Promise.resolve(promise)
    .then((result) => {
      if (entry !== activeSearch || entry.epoch !== searchSessionEpoch) return;
      if (result == null) {
        entry.state = "error";
        search.error = SEARCH_FAILURE_MESSAGE;
        return;
      }
      entry.state = "done";
      search.results = result;
      search.error = null;
    })
    .catch((reason) => {
      if (entry !== activeSearch || entry.epoch !== searchSessionEpoch) return;
      if (!isSearchReady()) {
        entry.state = "deferred";
        search.error = SEARCH_WAITING_MESSAGE;
      } else {
        entry.state = "error";
        search.error = searchErrorMessage(reason);
      }
    })
    .finally(() => {
      if (entry !== activeSearch || entry.epoch !== searchSessionEpoch) return;
      search.busy = false;
      if (entry.state === "deferred" && isSearchReady()) maybeStartDeferredSearch();
    });
}

function maybeStartDeferredSearch() {
  if (activeSearch?.state === "deferred" && activeSearch.epoch === searchSessionEpoch && isSearchReady()) {
    runSearch(activeSearch);
  }
}

function enqueueSearch(query, force = false) {
  const q = String(query ?? "").trim();
  const link = parseSpotifyLink(q);
  search.link = link;

  if (q && activeSearch?.q === q && activeSearch.epoch === searchSessionEpoch) {
    if (activeSearch.state === "debouncing" || activeSearch.state === "running" || activeSearch.state === "deferred") {
      return;
    }
    if (!force && !search.error) return;
  }

  clearTimeout(searchTimer);
  searchTimer = null;
  if (!q) {
    activeSearch = null;
    Object.assign(search, { submitted: false, results: null, busy: false, error: null });
    return;
  }

  const entry = { q, epoch: searchSessionEpoch, linkKey: linkKey(link), state: "debouncing" };
  activeSearch = entry;
  search.submitted = true;
  search.busy = true;
  search.error = null;
  searchTimer = setTimeout(() => {
    searchTimer = null;
    runSearch(entry);
  }, SEARCH_DEBOUNCE_MS);
}

function runSearchNow(query) {
  const q = String(query ?? "").trim();
  if (!activeSearch || activeSearch.q !== q || activeSearch.epoch !== searchSessionEpoch) {
    enqueueSearch(q);
  }
  clearTimeout(searchTimer);
  searchTimer = null;
  if (activeSearch) runSearch(activeSearch);
}

function openLink(link, text) {
  if (link.error) {
    enqueueSearch("");
    search.link = link;
    search.error = link.error;
    search.submitted = true;
    return;
  }
  if (link.kind !== "track") {
    if (route.name === link.kind && route.id === link.id) return;
    enqueueSearch("");
    search.query = "";
    navigate(link.kind, link.id);
    return;
  }
  const key = linkKey(link);
  if (activeSearch?.linkKey === key && activeSearch.epoch === searchSessionEpoch && activeSearch.state !== "error") return;
  search.results = null;
  runSearchNow(text);
}

export function queueSearch(query) {
  const link = parseSpotifyLink(query);
  if (link) { openLink(link, query); return; }
  if (search.link) search.results = null;
  enqueueSearch(query);
}

export function submitSearch(query) {
  const raw = String(query ?? "");
  search.query = raw;
  const q = raw.trim();
  const link = parseSpotifyLink(q);
  if (link) { openLink(link, q); return; }
  if (!q) { enqueueSearch(""); return; }
  runSearchNow(q);
}

export function retrySearch() {
  const q = search.query.trim();
  if (search.link) submitSearch(q);
  else if (q) enqueueSearch(q, true);
}

/* ---------------- Personalized discovery ---------------- */

const MADE_FOR_YOU_RULES = Object.freeze([
  ["discover-weekly", /^discover weekly$/],
  ["release-radar", /^release radar$/],
  ["daily-mix", /^daily mix \d+$/],
  ["on-repeat", /^on repeat$/],
  ["repeat-rewind", /^repeat rewind$/],
  ["time-capsule", /^time capsule$/],
  ["daylist", /\bdaylist\b/],
  ["your-top-songs", /^your top songs \d{4}$/],
]);

const normalizedPlaylistName = (value) => String(value ?? "").trim().replace(/\s+/g, " ").toLowerCase();

function classifyLibraryPlaylist(playlist) {
  const name = normalizedPlaylistName(typeof playlist === "string" ? playlist : playlist?.name);
  if (!name) return null;
  return MADE_FOR_YOU_RULES.find(([, pattern]) => pattern.test(name))?.[0] ?? null;
}

function personalizedPlaylistRank(playlist) {
  const kind = classifyLibraryPlaylist(playlist);
  if (!kind) return null;
  if (kind === "release-radar") return 0;
  if (kind === "daily-mix") {
    const number = Number(normalizedPlaylistName(typeof playlist === "string" ? playlist : playlist?.name).match(/^daily mix (\d+)$/)?.[1]);
    return Number.isInteger(number) && number >= 1 && number <= 6 ? number : 200 + (Number.isInteger(number) ? number : 99);
  }
  return kind === "discover-weekly" ? 100 : 300;
}

const isDjPlaylist = (playlist) => /^dj(?:\b|$)/.test(normalizedPlaylistName(typeof playlist === "string" ? playlist : playlist?.name));

const PERSONALIZED_DISCOVERY_BACKOFF_MS = 5_000;
const PERSONALIZED_DISCOVERY_QUERIES = Object.freeze(["Daily Mix", "Release Radar"]);
const PERSONALIZED_SEARCH_LIMIT = 20;
const MADE_FOR_YOU_PREFIX = "sr.made-for-you";

const personalizedDiscovery = $state({
  playlists: [], status: "idle", error: "", retryAfter: 0, sessionEpoch: 0,
});
let personalizedDiscoveryPromise = null;

function sameStrings(a, b) {
  if (a === b) return true;
  if (!Array.isArray(a) || !Array.isArray(b) || a.length !== b.length) return false;
  for (let i = 0; i < a.length; i++) if (a[i] !== b[i]) return false;
  return true;
}

function sameTree(a, b) {
  if (a === b) return true;
  if (!Array.isArray(a) || !Array.isArray(b) || a.length !== b.length) return false;
  for (let i = 0; i < a.length; i++) {
    const l = a[i], r = b[i];
    if (l === r) continue;
    if (!l || !r || l.kind !== r.kind || l.id !== r.id || l.name !== r.name || l.last_activity !== r.last_activity) return false;
    if (l.kind === "folder" && !sameTree(l.children, r.children)) return false;
  }
  return true;
}

function samePlaylistList(a, b) {
  if (a === b) return true;
  if (!Array.isArray(a) || !Array.isArray(b) || a.length !== b.length) return false;
  for (let i = 0; i < a.length; i++) {
    const l = a[i], r = b[i];
    if (l === r) continue;
    if (!l || !r || l.id !== r.id || l.name !== r.name || l.description !== r.description
      || l.owner !== r.owner || l.owner_id !== r.owner_id || l.cover_url !== r.cover_url
      || l.tracks_total !== r.tracks_total || !sameStrings(l.cover_urls, r.cover_urls)) return false;
  }
  return true;
}

function personalizedStorageKey(account) {
  return account ? `${MADE_FOR_YOU_PREFIX}.${encodeURIComponent(account)}` : "";
}

function hydratePersonalizedDiscovery(account) {
  if (!account || presentation.name || typeof localStorage === "undefined") return;
  if (personalizedDiscovery.status !== "idle" || personalizedDiscovery.playlists.length > 0) return;
  try {
    const raw = JSON.parse(localStorage.getItem(personalizedStorageKey(account)) ?? "[]");
    if (!Array.isArray(raw) || !raw.length) return;
    const cached = [];
    const seen = new Set();
    for (const item of raw) {
      const playlist = normalizeSearchPlaylist(item);
      if (playlist && !seen.has(playlist.id)) { seen.add(playlist.id); cached.push(playlist); }
    }
    if (cached.length) {
      personalizedDiscovery.playlists = cached;
      personalizedDiscovery.sessionEpoch = searchSessionEpoch;
    }
  } catch { /* storage unavailable or malformed */ }
}

function savePersonalizedDiscovery(account, playlists) {
  if (!account || presentation.name || typeof localStorage === "undefined") return;
  try {
    localStorage.setItem(personalizedStorageKey(account), JSON.stringify(playlists));
  } catch { /* storage unavailable */ }
}

function resetPersonalizedDiscoveryForSession() {
  personalizedDiscoveryPromise = null;
  Object.assign(personalizedDiscovery, { playlists: [], status: "idle", error: "", retryAfter: 0, sessionEpoch: searchSessionEpoch });
}

function isSpotifyOwner(playlist) {
  const values = [playlist?.owner_id, playlist?.owner]
    .map((v) => String(v ?? "").trim().toLowerCase())
    .filter(Boolean);
  return values.length > 0 && values.every((v) => /^spotify(?:$|[\s_-])/.test(v));
}

function normalizeSearchPlaylist(value) {
  const id = String(value?.id ?? "").trim();
  const name = String(value?.name ?? "").trim().replace(/\s+/g, " ");
  const lower = name.toLowerCase();
  if (!id || !name || !(lower.includes("daily") || lower === "release radar" || lower === "discover weekly")) return null;
  if (!isSpotifyOwner(value)) return null;
  return {
    ...value,
    id,
    uri: String(value.uri ?? "").trim() || `spotify:playlist:${id}`,
    name,
    description: String(value.description ?? "").replace(/\s+/gu, " ").trim(),
    owner: String(value.owner ?? value.owner_id ?? "").trim(),
    owner_id: String(value.owner_id ?? "").trim(),
    cover_url: String(value.cover_url ?? "").trim(),
    cover_urls: Array.isArray(value.cover_urls) ? value.cover_urls.filter((u) => typeof u === "string" && u.trim()) : [],
    tracks_total: Number.isFinite(Number(value.tracks_total)) && Number(value.tracks_total) > 0 ? Math.round(Number(value.tracks_total)) : 0,
    last_played: value.last_played ?? null,
    last_activity: value.last_activity ?? null,
  };
}

function mergePlaylistMetadata(primary, supplement) {
  const primaryOwner = String(primary?.owner ?? "").trim();
  const primaryOwnerId = String(primary?.owner_id ?? "").trim();
  const sparse = !primaryOwner || (primaryOwnerId && primaryOwner.toLowerCase() === primaryOwnerId.toLowerCase());
  return {
    ...supplement,
    ...primary,
    uri: primary.uri || supplement.uri,
    description: String(primary?.description ?? "").trim() || String(supplement?.description ?? "").trim(),
    owner: sparse ? (String(supplement?.owner ?? "").trim() || primaryOwner) : primaryOwner,
    owner_id: primary.owner_id || supplement.owner_id,
    cover_url: primary.cover_url || supplement.cover_url,
    cover_urls: primary.cover_urls?.length ? primary.cover_urls : supplement.cover_urls ?? [],
    tracks_total: Number(primary.tracks_total) > 0 ? primary.tracks_total : supplement.tracks_total ?? 0,
  };
}

export function mergePersonalizedPlaylists(rootlist = library) {
  const byId = new Map();
  for (const playlist of rootlist ?? []) {
    if (!playlist?.id || isDjPlaylist(playlist) || !classifyLibraryPlaylist(playlist)) continue;
    byId.set(playlist.id, playlist);
  }
  for (const playlist of personalizedDiscovery.playlists) {
    if (!playlist?.id || isDjPlaylist(playlist)) continue;
    const existing = byId.get(playlist.id);
    byId.set(playlist.id, existing ? mergePlaylistMetadata(existing, playlist) : playlist);
  }
  return [...byId.values()].sort((left, right) => {
    const lr = personalizedPlaylistRank(left) ?? Number.MAX_SAFE_INTEGER;
    const rr = personalizedPlaylistRank(right) ?? Number.MAX_SAFE_INTEGER;
    return lr !== rr ? lr - rr : String(left.name ?? "").localeCompare(String(right.name ?? ""));
  });
}

export function ensurePersonalizedDiscovery(rootlist = library) {
  if (!isSearchReady() || presentation.name) return Promise.resolve(personalizedDiscovery.playlists);
  if (personalizedDiscovery.sessionEpoch !== searchSessionEpoch) resetPersonalizedDiscoveryForSession();
  if (personalizedDiscoveryPromise) return personalizedDiscoveryPromise;
  if (personalizedDiscovery.status === "ready") return Promise.resolve(personalizedDiscovery.playlists);
  if (personalizedDiscovery.status === "error" && Date.now() < personalizedDiscovery.retryAfter) {
    return Promise.resolve(personalizedDiscovery.playlists);
  }
  const epoch = searchSessionEpoch;
  const hasDiscoverWeekly = (Array.isArray(rootlist) ? rootlist : []).some(
    (p) => normalizedPlaylistName(p?.name) === "discover weekly",
  );
  const queries = hasDiscoverWeekly ? PERSONALIZED_DISCOVERY_QUERIES : [...PERSONALIZED_DISCOVERY_QUERIES, "Discover Weekly"];
  Object.assign(personalizedDiscovery, { sessionEpoch: epoch, status: "loading", error: "", retryAfter: 0 });

  const pass = Promise.allSettled(
    queries.map((query) => Promise.resolve().then(() => api.search(query, PERSONALIZED_SEARCH_LIMIT))),
  ).then((settled) => {
    if (epoch !== searchSessionEpoch) return personalizedDiscovery.playlists;
    const seen = new Set();
    const found = [];
    let failures = 0;
    for (const result of settled) {
      if (result.status !== "fulfilled") { failures += 1; continue; }
      for (const raw of result.value?.playlists ?? []) {
        const playlist = normalizeSearchPlaylist(raw);
        if (playlist && !seen.has(playlist.id)) { seen.add(playlist.id); found.push(playlist); }
      }
    }
    if (found.length) {
      if (!samePlaylistList(personalizedDiscovery.playlists, found)) {
        personalizedDiscovery.playlists = found;
      }
      savePersonalizedDiscovery(session.username, found);
    }
    Object.assign(personalizedDiscovery, failures
      ? { status: "error", error: "Personalized playlists could not load.", retryAfter: Date.now() + PERSONALIZED_DISCOVERY_BACKOFF_MS }
      : { status: "ready", error: "", retryAfter: 0 });
    return personalizedDiscovery.playlists;
  }).finally(() => {
    if (personalizedDiscoveryPromise === pass) personalizedDiscoveryPromise = null;
  });
  personalizedDiscoveryPromise = pass;
  return pass;
}

/* ---------------- Library activity & tree edits ---------------- */

const activityNow = () => Math.floor(Date.now() / 1000);
const activityValue = (playlist) => {
  const value = Number(playlist?.last_activity);
  return Number.isFinite(value) ? value : Number.NEGATIVE_INFINITY;
};

export const libraryKind = (row) => (row?.uri?.startsWith("spotify:album:") ? "album" : "playlist");
export const isWritablePlaylist = (row) =>
  libraryKind(row) === "playlist" && !!row?.owner_id && !!session.username && row.owner_id === session.username;
const writablePlaylistsDerived = $derived(library.filter(isWritablePlaylist));
export const writablePlaylists = () => writablePlaylistsDerived;

function reconcilePlaylistRow(target, incoming) {
  for (const key of Object.keys(incoming)) {
    const next = incoming[key];
    if (key === "cover_urls") {
      if (!next?.length && target.cover_urls?.length) continue;
      if (!sameStrings(target.cover_urls, next)) target.cover_urls = next;
    } else if (key === "cover_url") {
      if (!next && target.cover_url) continue;
      if (target.cover_url !== next) target.cover_url = next;
    } else if (target[key] !== next) {
      target[key] = next;
    }
  }
  for (const key of Object.keys(target)) {
    if (!(key in incoming) && key !== "cover_url" && key !== "cover_urls") delete target[key];
  }
  return target;
}

export function setLibrary(playlists, { fresh = false, tree } = {}) {
  if (presentation.name && !fresh) return;
  libraryAuthorityGeneration += 1;
  if (tree !== undefined && !sameTree(libraryState.tree, tree)) libraryState.tree = tree;
  const ordered = [...(playlists ?? [])].sort((a, b) => {
    const av = activityValue(a), bv = activityValue(b);
    return av === bv ? 0 : bv - av;
  });
  // Reconcile existing playlist rows in place so unchanged cached rows never trigger DOM/cover churn.
  const existingById = new Map();
  for (const row of library) if (row?.id && !existingById.has(row.id)) existingById.set(row.id, row);
  const nextRows = ordered.map((incoming) => {
    const existing = incoming?.id ? existingById.get(incoming.id) : null;
    if (!existing) return incoming;
    existingById.delete(incoming.id);
    return reconcilePlaylistRow(existing, incoming);
  });
  for (let i = 0; i < nextRows.length; i++) {
    if (library[i] !== nextRows[i]) library[i] = nextRows[i];
  }
  if (library.length !== nextRows.length) library.length = nextRows.length;
  const present = new Set(nextRows.map((p) => p.id));
  for (const id of libraryCoverRequests.keys()) if (!present.has(id)) libraryCoverRequests.delete(id);
  libraryState.loaded = true;
  if (fresh) libraryState.fresh = true;
}

export function libraryRailEntries(playlists, tree, pinnedIds = [], filter = "", collapsedIds = [], customOrder = []) {
  const byId = new Map(playlists.map((p) => [p.id, p]));
  const rank = new Map(playlists.map((p, i) => [p.id, i]));
  const pinned = new Set(pinnedIds);
  const pinnedRank = new Map(pinnedIds.map((id, i) => [id, i]));
  const collapsed = new Set(collapsedIds);
  const orderIndex = new Map();
  if (Array.isArray(customOrder) && customOrder.length > 0) {
    for (let i = 0; i < customOrder.length; i++) {
      const key = customOrder[i];
      if (typeof key === "string" && !orderIndex.has(key)) orderIndex.set(key, i);
    }
  }
  const seen = new Set();
  const pinnedRows = [];
  const query = filter.trim().toLocaleLowerCase();
  const matches = (p) => !query || p.name?.toLocaleLowerCase().includes(query);
  const before = (l, r) => (l.at !== r.at ? (r.at > l.at ? 1 : -1) : l.rank === r.rank ? 0 : l.rank < r.rank ? -1 : 1);
  const rowKey = (row) => (row.kind === "folder" ? `folder:${row.id}` : `playlist:${row.playlist.id}`);
  const compareRows = (l, r) => {
    if (orderIndex.size > 0) {
      const li = orderIndex.get(rowKey(l));
      const ri = orderIndex.get(rowKey(r));
      if (li !== undefined && ri !== undefined) return li - ri;
      if (li === undefined && ri !== undefined) return -1;
      if (li !== undefined && ri === undefined) return 1;
    }
    return before(l, r);
  };
  const comparePinned = (l, r) => {
    const lp = pinnedRank.get(l.playlist.id) ?? Infinity;
    const rp = pinnedRank.get(r.playlist.id) ?? Infinity;
    return lp !== rp ? lp - rp : before(l, r);
  };

  function playlistRow(playlist) {
    const id = playlist?.id;
    if (!id || seen.has(id)) return null;
    seen.add(id);
    if (!matches(playlist)) return null;
    const row = { kind: "playlist", playlist, at: activityValue(playlist), rank: rank.get(id) ?? Infinity };
    if (pinned.has(id)) { pinnedRows.push(row); return null; }
    return row;
  }

  function collect(nodes) {
    const rows = [];
    for (const node of nodes) {
      if (node.kind === "folder") {
        const children = collect(node.children ?? []);
        if (!children.length && (query || node.children?.length)) continue;
        const stamp = Number(node.last_activity);
        let folder = { kind: "folder", id: node.id, name: node.name, children, at: Number.isFinite(stamp) ? stamp : Number.NEGATIVE_INFINITY, rank: Infinity };
        let lead = children[0];
        if (orderIndex.size > 0) {
          for (let i = 1; i < children.length; i++) {
            if (before(children[i], lead) < 0) lead = children[i];
          }
        }
        if (lead && before(lead, folder) < 0) folder = { ...folder, at: lead.at, rank: lead.rank };
        rows.push(folder);
      } else if (node.kind === "playlist") {
        const row = playlistRow(byId.get(node.id));
        if (row) rows.push(row);
      }
    }
    rows.sort(compareRows);
    return rows;
  }

  const roots = collect(Array.isArray(tree) ? tree : []);
  for (const playlist of playlists) {
    const row = playlistRow(playlist);
    if (row) roots.push(row);
  }
  roots.sort(compareRows);
  pinnedRows.sort(comparePinned);
  const entries = pinnedRows.map(({ playlist }) => ({ kind: "playlist", playlist, depth: 0, parent: null }));
  const countOf = (rows) => rows.reduce((sum, row) => sum + (row.kind === "folder" ? countOf(row.children) : 1), 0);
  function flatten(rows, depth, parent) {
    for (const row of rows) {
      if (row.kind === "folder") {
        if (query) { flatten(row.children, 0, row.id); continue; }
        const shut = collapsed.has(row.id);
        entries.push({ kind: "folder", id: row.id, name: row.name, depth, parent, collapsed: shut, count: countOf(row.children) });
        if (!shut) flatten(row.children, depth + 1, row.id);
      } else {
        entries.push({ kind: "playlist", playlist: row.playlist, depth, parent });
      }
    }
  }
  flatten(roots, 0, null);
  if (query) {
    entries.sort((l, r) => {
      const lPin = pinned.has(l.playlist.id);
      const rPin = pinned.has(r.playlist.id);
      if (lPin !== rPin) return Number(rPin) - Number(lPin);
      if (lPin) {
        const lp = pinnedRank.get(l.playlist.id) ?? Infinity;
        const rp = pinnedRank.get(r.playlist.id) ?? Infinity;
        if (lp !== rp) return lp - rp;
      }
      if (orderIndex.size > 0) {
        const li = orderIndex.get(`playlist:${l.playlist.id}`);
        const ri = orderIndex.get(`playlist:${r.playlist.id}`);
        if (li !== undefined && ri !== undefined) return li - ri;
        if (li === undefined && ri !== undefined) return -1;
        if (li !== undefined && ri === undefined) return 1;
      }
      return (rank.get(l.playlist.id) ?? Infinity) - (rank.get(r.playlist.id) ?? Infinity);
    });
  }
  return entries;
}

export function promotePlaylist(id, { played = false } = {}) {
  if (!id || presentation.name) return false;
  const index = library.findIndex((p) => p?.id === id);
  if (index < 0) return false;
  const playlist = library[index];
  const at = activityNow();
  playlist.last_activity = at;
  if (played) { playlist.last_played = at; libraryState.fresh = true; }
  if (index === 0) return true;
  library.splice(index, 1);
  library.unshift(playlist);
  return true;
}

export function insertPlaylist(playlist) {
  const id = typeof playlist?.id === "string" ? playlist.id : "";
  if (!id) return false;
  if (library.some((entry) => entry?.id === id)) return applyPlaylistSummary(playlist);
  library.unshift({ ...playlist, last_activity: playlist.last_activity ?? activityNow() });
  return true;
}

function applyPlaylistSummary(summary) {
  const id = typeof summary?.id === "string" ? summary.id : "";
  if (!id) return false;
  const row = library.find((p) => p?.id === id);
  if (!row) return false;
  for (const key of Object.keys(summary)) {
    const value = summary[key];
    if ((key === "last_activity" || key === "last_played") && value == null) continue;
    if (row[key] !== value) row[key] = value;
  }
  return true;
}

/** Renames a playlist and shows the new name in the library and the open page. */
export async function renamePlaylist(id, name) {
  const epoch = searchSessionEpoch;
  await api.renamePlaylist(id, name);
  if (epoch !== searchSessionEpoch) return;
  applyPlaylistSummary({ id, name });
  if (detail.playlist?.id === id) detail.playlist = { ...detail.playlist, name };
}

const editFailed = (what, error) => {
  ui.error = `${what} ${error instanceof Error ? error.message : String(error ?? "")}`.trim();
};

const treeEditQueue = createSerialQueue();
function serializeTreeEdit(edit, onStale = () => false) {
  const epoch = searchSessionEpoch;
  return treeEditQueue.run(() => (epoch === searchSessionEpoch ? edit() : onStale()));
}

async function editTree(next, write, failure) {
  const epoch = searchSessionEpoch;
  const previous = libraryState.tree;
  libraryState.tree = next;
  const shown = libraryState.tree;
  try {
    await write();
    return epoch === searchSessionEpoch;
  } catch (error) {
    if (epoch !== searchSessionEpoch) return false;
    if (libraryState.tree === shown) libraryState.tree = previous;
    editFailed(failure, error);
    return false;
  }
}

const libraryItemName = (item) =>
  item.kind === "folder"
    ? findFolder(libraryState.tree, item.id)?.name ?? "this folder"
    : library.find((row) => row.id === item.id)?.name ?? "this playlist";

export function createLibraryFolder(name, parent = null) {
  return serializeTreeEdit(async () => {
    const epoch = searchSessionEpoch;
    const folder = await api.createFolder(name.trim(), parent);
    if (epoch !== searchSessionEpoch) throw new Error("The Spotify session changed.");
    if (!findFolder(libraryState.tree, folder.id)) {
      libraryState.tree = insertFirst(libraryState.tree, parent, folder);
    }
    return folder;
  }, () => { throw new Error("The Spotify session changed."); });
}

export function renameLibraryFolder(id, name) {
  return serializeTreeEdit(() => {
    const folder = findFolder(libraryState.tree, id);
    const trimmed = name.trim();
    if (!folder || !trimmed || trimmed === folder.name) return false;
    return editTree(renameFolder(libraryState.tree, id, trimmed), () => api.renameFolder(id, trimmed), `Could not rename "${folder.name}".`);
  });
}

export function deleteLibraryFolder(id) {
  return serializeTreeEdit(async () => {
    const epoch = searchSessionEpoch;
    await api.deleteFolder(id);
    if (epoch !== searchSessionEpoch) throw new Error("The Spotify session changed.");
    const { tree, playlistIds } = removeFolder(libraryState.tree, id);
    libraryState.tree = tree;
    const gone = new Set(playlistIds);
    for (let i = library.length - 1; i >= 0; i--) if (gone.has(library[i]?.id)) library.splice(i, 1);
  }, () => { throw new Error("The Spotify session changed."); });
}

export function moveLibraryItem(item, folder = null) {
  return serializeTreeEdit(() => {
    const next = moveItem(libraryState.tree, item, folder);
    if (!next) return false;
    return editTree(next, () => api.moveLibraryItem(item, folder), `Could not move "${libraryItemName(item)}".`);
  });
}

export function removeFromLibrary(id) {
  return serializeTreeEdit(async () => {
    const epoch = searchSessionEpoch;
    const authority = libraryAuthorityGeneration;
    const index = library.findIndex((row) => row?.id === id);
    if (index < 0) return false;
    const row = library[index];
    const previous = libraryState.tree;
    library.splice(index, 1);
    libraryState.tree = removePlaylist(previous, id);
    const shown = libraryState.tree;
    try {
      await api.deletePlaylist(id);
      return epoch === searchSessionEpoch;
    } catch (error) {
      if (epoch !== searchSessionEpoch) return false;
      if (authority === libraryAuthorityGeneration) {
        if (!library.some((entry) => entry?.id === id)) library.splice(Math.min(index, library.length), 0, row);
        if (libraryState.tree === shown) libraryState.tree = previous;
      }
      editFailed(`Could not remove "${row.name}" from your library.`, error);
      return false;
    }
  });
}

export async function addToLibrary(playlist) {
  const epoch = searchSessionEpoch;
  const { tracks: _tracks, excluded_track_ids: _excluded, ...row } = playlist ?? {};
  try {
    const summary = await api.followPlaylist(row);
    if (epoch !== searchSessionEpoch) return false;
    insertPlaylist(summary);
    return true;
  } catch (error) {
    if (epoch !== searchSessionEpoch) return false;
    editFailed(`Could not add "${playlist?.name ?? "this playlist"}" to your library.`, error);
    return false;
  }
}

/* ---------------- Saved tracks & follows ---------------- */

const browseLikedFirstPage = () => likedFirstPage.load("first", () => dataRead("browse_liked_songs", { cursor: null }));

const savedTracksListeners = new Set();
export function watchSavedTracks(listener) {
  savedTracksListeners.add(listener);
  return () => savedTracksListeners.delete(listener);
}

export function savedTracksChanged(change = null) {
  likedFirstPage.clear();
  for (const listener of savedTracksListeners) listener(change);
}

export function artistFollowChanged(artist, following) {
  if (!followed.loaded || !artist?.id) return;
  const present = followed.artists.some((e) => e.id === artist.id);
  if (following && !present) {
    followed.artists = [{ id: artist.id, name: artist.name ?? "", cover_url: artist.cover_url ?? "" }, ...followed.artists];
  } else if (!following && present) {
    followed.artists = followed.artists.filter((e) => e.id !== artist.id);
  }
}

/* ---------------- Cache stats & cover URLs ---------------- */

export const cacheStats = $state({ audio: null, covers: null, loading: false, error: null, updatedAt: 0 });
let cacheStatsRequest = null;
let cacheStatsGeneration = 0;
const cacheClearQueue = createSerialQueue();

function invalidateCacheStatsRead() {
  cacheStatsGeneration += 1;
  cacheStatsRequest = null;
  cacheStats.loading = false;
}

function applyCacheStats(payload) {
  cacheStats.audio = payload?.audio ?? null;
  cacheStats.covers = payload?.covers ?? null;
  cacheStats.updatedAt = Date.now();
  cacheStats.error = null;
}

export function refreshCacheStats() {
  if (cacheStatsRequest) return cacheStatsRequest;
  const generation = ++cacheStatsGeneration;
  cacheStats.loading = true;
  cacheStats.error = null;
  const request = api.getCacheStats()
    .then((payload) => {
      if (generation === cacheStatsGeneration && cacheStatsRequest === request) applyCacheStats(payload);
      return payload;
    })
    .catch((error) => {
      if (generation === cacheStatsGeneration && cacheStatsRequest === request) {
        cacheStats.error = String(error || "Could not measure caches.");
      }
      throw error;
    })
    .finally(() => {
      if (generation === cacheStatsGeneration && cacheStatsRequest === request) {
        cacheStats.loading = false;
        cacheStatsRequest = null;
      }
    });
  cacheStatsRequest = request;
  return request;
}

export function clearCache(kind) {
  return cacheClearQueue.run(async () => {
    invalidateCacheStatsRead();
    const generation = cacheStatsGeneration;
    try {
      const payload = await api.clearCache(kind);
      invalidateCacheStatsRead();
      if (kind === "audio") applyCacheDelta({ reset: true });
      applyCacheStats(payload);
      return payload;
    } catch (error) {
      if (generation === cacheStatsGeneration) cacheStats.error = String(error || "Could not clear the cache.");
      throw error;
    }
  });
}

export function isCoverProtocolUrl(src) {
  return typeof src === "string" && (
    src.startsWith("http://cover.localhost/") || src.startsWith("https://cover.localhost/") || src.startsWith("cover://")
  );
}

/** Request fixed cover thumbnail buckets (`w=96` <=48px, `w=320` <=160px) to avoid full-res decodes. */
export function coverUrl(url, size = 0) {
  if (!url) return "";
  const converted = convertFileSrc(url, "cover");
  if (!(size > 0) || !isCoverProtocolUrl(converted)) return converted;
  const bucket = size <= 48 ? 96 : size <= 160 ? 320 : 0;
  return bucket ? `${converted}${converted.includes("?") ? "&" : "?"}w=${bucket}` : converted;
}

/* ---------------- Commands (exact contract names) ---------------- */

let previewLeaseIdSequence = 0;
export function allocatePreviewLeaseId() {
  if (previewLeaseIdSequence >= Number.MAX_SAFE_INTEGER) throw new Error("Preview lease ID exhausted.");
  return ++previewLeaseIdSequence;
}

let playbackSpeedRequestGeneration = 0;

function requestPlaying(target, startPlayback = null) {
  const previous = playback.playing;
  const at = currentPositionMs();
  const generation = ++playingRequestGeneration;
  const authority = playingAuthorityGeneration;
  seekAuthorityGeneration += 1;
  playback.playing = target;
  anchorPlayhead(at);
  syncPlayheadTicker(true);
  const rollback = () => {
    if (generation !== playingRequestGeneration || authority !== playingAuthorityGeneration) return;
    playback.playing = previous;
    anchorPlayhead(currentPositionMs());
    syncPlayheadTicker(true);
  };
  const command = target ? "play" : "pause";
  const start = pendingStart?.generation === lazyQueue.generation ? pendingStart : null;
  const carried = start !== null && !start.queueSent;
  if (carried) start.startPaused = !target;
  const sent = startPlayback ? startPlayback()
    : start ? start.settled.then(() => {
      if (generation !== playingRequestGeneration) return;
      if (start.generation !== lazyQueue.generation) return rollback();
      if (carried && start.landed) return;
      return invoke(command);
    })
    : invoke(command);
  return sent.catch((error) => { rollback(); throw error; });
}

let skipBacklog = null;
const atLoadedTail = () => !!lazyQueue.source && playback.current_index >= playback.queue.length - 1;

function skip(command) {
  beginPlayback(true, { skip: true });
  const generation = skipGeneration;
  const ahead = skipBacklog;
  if (!ahead && !(command === "next" && atLoadedTail())) return invoke(command);
  let sent;
  const turn = new Promise((resolve) => { sent = resolve; });
  skipBacklog = turn;
  turn.then(() => { if (skipBacklog === turn) skipBacklog = null; });
  return (async () => {
    try {
      if (ahead) await ahead;
      if (command === "next" && atLoadedTail()) {
        try { await backfillLazyQueue(true); }
        catch (error) {
          if (generation === skipGeneration) editFailed("Could not load more of this artist.", error);
        }
      }
      if (generation !== skipGeneration) return;
      return invoke(command);
    } finally {
      sent();
    }
  })();
}

function requestVolume(percent) {
  if (!Number.isFinite(percent)) return Promise.reject(new Error("Volume must be a number."));
  const target = Math.min(100, Math.max(0, Math.round(percent)));
  const generation = ++volumeRequestGeneration;
  const authority = volumeAuthorityGeneration;
  volumePendingGeneration = generation;
  playback.volume = target;
  return invoke("set_volume", { percent: target }).then(() => {
    if (generation === volumeRequestGeneration && authority === volumeAuthorityGeneration) confirmedVolume = target;
  }).finally(() => {
    if (volumePendingGeneration === generation) {
      volumePendingGeneration = null;
      playback.volume = confirmedVolume;
    }
  });
}

export const canvasLookups = createCanvasLookups((id) => invoke("browse_canvas", { id }));

export const api = {
  selectOutput: (deviceId = null) => {
    beginPlayback(true);
    return invoke("select_output", { deviceId }).catch((error) => { ui.error = String(error); throw error; });
  },
  play: () => requestPlaying(true),
  pause: () => requestPlaying(false),
  setWindowVisible: (visible, refresh = false) => invoke("set_window_visible", { visible, refresh }),
  next: () => skip("next"),
  previous: () => skip("previous"),
  seek: (ms) => {
    const target = Math.max(0, Math.round(ms));
    const generation = ++seekRequestGeneration;
    const authority = seekAuthorityGeneration;
    const previousPosition = currentPositionMs();
    anchorPlayhead(target);
    syncPlayheadTicker(true);
    return invoke("seek", { positionMs: target }).catch((error) => {
      if (generation === seekRequestGeneration && authority === seekAuthorityGeneration) {
        anchorPlayhead(previousPosition);
        syncPlayheadTicker(true);
      }
      throw error;
    });
  },
  setVolume: (percent) => requestVolume(percent),
  setShuffle: (enabled) => invoke("set_shuffle", { enabled: !!enabled }),
  setRepeat: (mode) => invoke("set_repeat", { mode }),
  setPlaybackSpeed: (speed) => {
    const target = Number(speed);
    if (!Number.isFinite(target) || target < 0.5 || target > 4) {
      return Promise.reject(new Error("Playback speed must be between 0.5 and 4.0."));
    }
    const previous = playback.playback_speed;
    const generation = ++playbackSpeedRequestGeneration;
    playback.playback_speed = target;
    return invoke("set_playback_speed", { speed: target }).catch((error) => {
      if (generation === playbackSpeedRequestGeneration) playback.playback_speed = previous;
      throw error;
    });
  },
  playQueue: (queue, index, context = "", { automaticStart = false } = {}) => {
    beginPlayback();
    const source = String(context ?? "").trim();
    return invoke("play_queue", { queue: contextTracks(queue, source), index, context: source, automaticStart });
  },
  playlistQueueStatus: (playlistId) => dataRead("playlist_queue_status", { playlistId }),
  resumePlaylistQueue: (playlistId, members) => {
    beginPlayback();
    return requestPlaying(true, () => invoke("resume_playlist_queue", { playlistId, members }));
  },
  playQueueIndex: (index) => { beginPlayback(true); return invoke("play_queue_index", { index }); },
  addQueue: (track, context = "") => {
    queueEditGeneration++;
    const source = String(context ?? "").trim();
    return invoke("add_queue", { track: contextTrack(track, source), context: source });
  },
  addQueueBatch: (tracks, context = "") => {
    queueEditGeneration++;
    const source = String(context ?? "").trim();
    return invoke("add_queue_batch", { tracks: contextTracks(tracks, source), context: source });
  },
  playNext: (track, context = "") => {
    queueEditGeneration++;
    const source = String(context ?? "").trim();
    return invoke("play_next", { track: contextTrack(track, source), context: source });
  },
  playNextBatch: (tracks, context = "") => {
    queueEditGeneration++;
    const source = String(context ?? "").trim();
    return invoke("play_next_batch", { tracks: contextTracks(tracks, source), context: source });
  },
  removeQueue: (index) => { queueEditGeneration++; return invoke("remove_queue", { index }); },
  removeQueueBatch: (indices) => { queueEditGeneration++; return invoke("remove_queue_batch", { indices }); },
  moveQueue: (from, to) => { queueEditGeneration++; return invoke("move_queue", { from, to }); },
  moveUpcoming: (from, to, targetPriority = null) => {
    queueEditGeneration++;
    return invoke("move_upcoming", {
      from,
      to,
      ...(targetPriority === null ? {} : { targetPriority }),
    });
  },
  clearUpcoming: (priorityOnly = false) => {
    queueEditGeneration++;
    return invoke("clear_upcoming", { priorityOnly: !!priorityOnly });
  },
  getHistory: (offset = 0, limit = 100, query = "", sort = "recent") =>
    dataRead("get_history", { offset, limit, query, sort }),
  clearHistory: () => invoke("clear_history"),
  getTrackEdit: (trackId, playlistId = null) => invoke("get_track_edit", { trackId, playlistId }),
  getTrackWaveform: (trackId) => invoke("get_track_waveform", { trackId }).then(decodeTrackWaveform),
  cancelTrackWaveform: (trackId) => invoke("cancel_track_waveform", { trackId }),
  saveTrackEdit: (trackId, durationMs, cuts, loopRange = null) =>
    invoke("save_track_edit", { trackId, durationMs, cuts, loopRange }),
  deleteTrackEdit: (trackId) => invoke("delete_track_edit", { trackId }),
  previewTrackEdit: (track, cuts, loopRange = null, positionMs = 0, previewLeaseId) => {
    beginPlayback(true);
    const source = lazyQueue.source;
    const accepted = lazyQueue.suspendedLease?.id === previewLeaseId && lazyQueue.suspendedLease.accepted;
    const lease = (lazyQueue.suspendedLease = { id: previewLeaseId, accepted });
    return invoke("preview_track_edit", {
      track, cuts, loopRange, positionMs: Math.max(0, Math.round(Number(positionMs) || 0)), previewLeaseId,
    }).then((value) => {
      if (source === lazyQueue.source && lazyQueue.suspendedLease?.id === previewLeaseId) {
        lazyQueue.suspendedLease.accepted = true;
      }
      return value;
    }).catch((error) => {
      if (lazyQueue.suspendedLease === lease && !lease.accepted) resumeLazyQueue(source, previewLeaseId);
      throw error;
    });
  },
  restorePreview: (previewLeaseId) => {
    if (lazyQueue.suspendedLease?.id === previewLeaseId) beginPlayback(true);
    const source = lazyQueue.source;
    return invoke("restore_preview", { previewLeaseId }).then((value) => {
      resumeLazyQueue(source, previewLeaseId);
      return value;
    });
  },
  setPlaylistTrackEditEnabled: (playlistId, trackId, enabled) =>
    invoke("set_playlist_track_edit_enabled", { playlistId, trackId, enabled: !!enabled }),
  setPlaylistTrackExcluded: (playlistId, trackId, excluded) =>
    invoke("set_playlist_track_excluded", { playlistId, trackId, excluded: !!excluded }),
  search: (query, limit = SEARCH_LIMIT) => dataRead("search", { query, limit }),
  browseTrack: (id) => dataRead("browse_track", { id }),
  browseArtistCatalogue: (id, releaseTypes = ["albums", "singles"], offset = 0, limit = 4) =>
    dataRead("browse_artist_catalogue", { id, releaseTypes, offset, limit }),
  touchPlaylist: (id) => invoke("touch_playlist", { id }),
  touchPlaylistActivity: (id) => invoke("touch_playlist_activity", { id }),
  getTrackPlaylists: (uri) => sessionInvoke("get_track_playlists", { uri }),
  browseTrackCredits: (id) => sessionInvoke("browse_track_credits", { id }),
  browseTrackLyrics: (id) => sessionInvoke("browse_track_lyrics", { id }),
  getCacheStats: () => invoke("get_cache_stats"),
  clearCache: (kind) => invoke("clear_cache", { kind }),
  setAudioCacheLimit: (mb) => mutateAppSettings("audio_cache_limit_mb", "set_audio_cache_limit", { mb }),
  setNormalisation: (enabled) => mutateAppSettings("normalisation", "set_normalisation", { enabled: !!enabled }),
  setSoloistQuality: (quality) => mutateAppSettings("soloist_quality", "set_soloist_quality", { quality }),
  setFreshnessShuffle: (enabled) => mutateAppSettings("freshness_shuffle", "set_freshness_shuffle", { enabled: !!enabled }),
  listAudioOutputDevices: () => invoke("list_audio_output_devices"),
  setAudioOutputDevice: (device) => mutateAppSettings("audio_output_device", "set_audio_output_device", { device: device || null }),
  setRememberDeviceVolume: (enabled) => mutateAppSettings("remember_device_volume", "set_remember_device_volume", { enabled: !!enabled }),
  setSpotifyListeningEnabled: async (enabled) => {
    const result = await mutateAppSettings("spotify_listening_enabled", "set_spotify_listening_enabled", { enabled: !!enabled });
    if (result.apply_error) throw new Error(result.apply_error);
    return result.settings;
  },
  setLaunchAtLogin: (enabled) => mutateAppSettings("launch_at_login", "set_launch_at_login", { enabled: !!enabled }),
  setStartMinimized: (enabled) => mutateAppSettings("start_minimized", "set_start_minimized", { enabled: !!enabled }),
  setMinimizeToTray: (enabled) => mutateAppSettings("minimize_to_tray", "set_minimize_to_tray", { enabled: !!enabled }),
  setAnimatedCanvas: (enabled) => mutateAppSettings("animated_canvas", "set_animated_canvas", { enabled: !!enabled }),
  setDevicesEnabled: (enabled) => mutateAppSettings("devices_enabled", "set_devices_enabled", { enabled: !!enabled }),
  setPlaybackBackend: (backend) => mutateAppSettings("playback_backend", "set_playback_backend", { backend }),
  enableAccountCanvas: () => invoke("enable_account_canvas").then((wrote) => {
    if (wrote) canvasLookups.forget();
    return wrote;
  }),
  browseShow: (id) => invoke("browse_show", { id }),
  showEpisodeIndex: (rid) => sessionInvoke("show_episode_index", { rid }),
  showEpisodeRows: (rid, indices) => dataRead("show_episode_rows", { rid, indices }),
  searchShowEpisodes: (rid, query) => sessionInvoke("search_show_episodes", { rid, query }),
  closeShow: (rid) => invoke("close_show", { rid }),
  playShowEpisodes: (rid, indices, index) => { beginPlayback(); return invoke("play_show_episodes", { rid, indices, index }); },
  browseEpisode: (id) => dataRead("browse_episode", { id }),
  browseProfile: (username) => sessionInvoke("browse_profile", { username }),
  browseLikedSongs: (cursor = null) =>
    cursor == null ? browseLikedFirstPage() : dataRead("browse_liked_songs", { cursor }),
  browsePlaylist: (id) => dataRead("browse_playlist", { id }),
  refreshPlaylist,
  browseRadio: (id) => dataRead("browse_radio", { id }),
  browsePlaylistRecommendations: (id) => dataRead("browse_playlist_recommendations", { id }),
  browseAlbum: (id) => dataRead("browse_album", { id }),
  browseArtist: (id) => dataRead("browse_artist", { id }),
  browseArtistSongwriter: (id, name) => dataRead("browse_artist_songwriter", { id, name }),
  browseFollowedArtists: () => sessionInvoke("browse_followed_artists"),
  browseSavedShows: () => sessionInvoke("browse_saved_shows"),
  createPlaylist: (name) => sessionInvoke("create_playlist", { name }),
  renamePlaylist: (id, name) => sessionInvoke("rename_playlist", { id, name }),
  deletePlaylist: (id) => sessionInvoke("delete_playlist", { id }),
  followPlaylist: (playlist) => sessionInvoke("follow_playlist", { playlist }),
  createFolder: (name, parent = null) => sessionInvoke("create_folder", { name, parent }),
  renameFolder: (id, name) => sessionInvoke("rename_folder", { id, name }),
  deleteFolder: (id) => sessionInvoke("delete_folder", { id }),
  moveLibraryItem: (item, folder = null) => sessionInvoke("move_library_item", { item, folder }),
  addPlaylistTracks: (id, uris) => sessionInvoke("add_playlist_tracks", { id, uris }),
  removePlaylistTracks: (id, uris, expectedSnapshotId = null) =>
    sessionInvoke("remove_playlist_tracks", { id, uris, expectedSnapshotId }),
  reorderPlaylistTracks: (id, from, to, rowCount) =>
    sessionInvoke("reorder_playlist_tracks", { id, from, to, rowCount }),
  login: () => invoke("login"),
  logout: () => invoke("logout"),
  getState: () => dataRead("get_state"),
};

/* ---------------- Playlist recommendations cache ---------------- */

const recommendationsKey = (id, revision) => `${id}\u0000${revision ?? ""}`;

function dropOlderRecommendationRevisions(playlistId, keepKey) {
  const prefix = `${playlistId}\u0000`;
  for (const key of [...playlistRecommendationsCache.keys(), ...playlistRecommendationsCache.pendingKeys()]) {
    if (key.startsWith(prefix) && key !== keepKey) playlistRecommendationsCache.delete(key);
  }
}

export function loadPlaylistRecommendations(id, revision = "") {
  const playlistId = String(id ?? "").trim();
  if (!playlistId) return Promise.resolve([]);
  const epoch = searchSessionEpoch;
  const key = recommendationsKey(playlistId, revision);
  dropOlderRecommendationRevisions(playlistId, key);
  return playlistRecommendationsCache.load(key, () =>
    Promise.resolve(api.browsePlaylistRecommendations(playlistId)).then((payload) => {
      if (epoch !== searchSessionEpoch) throw new Error("The Spotify session changed.");
      return Array.isArray(payload?.tracks) ? payload.tracks : [];
    }),
  );
}

export function removePlaylistRecommendation(id, revision = "", uri) {
  const playlistId = String(id ?? "").trim();
  const recommendationUri = String(uri ?? "").trim();
  if (!playlistId || !recommendationUri) return false;
  const key = recommendationsKey(playlistId, revision);
  const cached = playlistRecommendationsCache.peek(key);
  if (!Array.isArray(cached)) return false;
  const tracks = cached.filter((track) => track?.uri !== recommendationUri);
  if (tracks.length === cached.length) return false;
  playlistRecommendationsCache.set(key, tracks);
  return true;
}

export function togglePlay() {
  if (!playback.queue.length) return;
  if (playback.current_index < 0) {
    const first = playback.upcoming?.[0];
    if (first >= 0 && first < playback.queue.length && !playback.queue[first]?.unavailable) {
      api.playQueueIndex(first).catch(() => {});
    }
    return;
  }
  if (playback.queue[playback.current_index]?.unavailable) return;
  requestPlaying(!playback.playing).catch(() => {});
}

/** Arm the loopback OAuth listener via `login` before opening the browser URL. */
export async function openAuthUrl() {
  if (session.authPending || !playback.auth_url) return;
  const url = playback.auth_url;
  session.authPending = true;
  session.error = null;
  try {
    await api.login();
  } catch (error) {
    session.error = String(error?.message ?? error);
    return;
  } finally {
    session.authPending = false;
  }
  openUrl(url).catch((error) => {
    session.error = `Could not open your browser: ${String(error?.message ?? error)}`;
  });
}

/* ---------------- Event wiring ---------------- */

let bootstrapped = false;
const describeWiringFailure = (error) => String(error instanceof Error ? error.message : error);
const REFRESHED_ROW_FIELDS = ["cached", "play_count", "unavailable", "unavailable_reason", "added_at"];

function handlePlaylistRefresh(e) {
  const fresh = e.payload;
  const id = fresh?.id;
  if (!id) return;
  if (fresh.membership_fresh === true && playlistRefreshRequests.size && Array.isArray(fresh.tracks)) {
    notifyPlaylistRefresh(id, { page: fresh });
  }
  if (route.name !== "playlist" || route.id !== id) return;
  if (fresh.membership_fresh === true) detail.playlistMembershipUnavailable = false;
  const open = detail.playlist;
  if (!open) { detail.playlist = fresh; return; }
  detail.playlist = {
    ...open, ...fresh,
    cover_urls: sameStrings(open.cover_urls, fresh.cover_urls) ? open.cover_urls : fresh.cover_urls,
    rows_complete: fresh.rows_complete === true, membership_fresh: fresh.membership_fresh === true,
    tracks: refreshedRows(open.tracks ?? [], fresh.tracks ?? []),
  };
}

function handlePlaylistMembershipVerified({ payload }) {
  const { id, snapshot_id } = payload;
  if (!id || playback.auth_state !== "ready") return;
  if (playlistRefreshRequests.size) notifyPlaylistRefresh(id, { snapshot: snapshot_id });
  if (route.name !== "playlist" || route.id !== id) return;
  verifiedPlaylist = { seq: browseSeq, id, snapshot_id };
  const open = detail.playlist;
  if (open?.id === id && open.snapshot_id === snapshot_id) {
    detail.playlistMembershipUnavailable = false;
    if (open.membership_fresh !== true) detail.playlist = { ...open, membership_fresh: true };
  }
}

function handlePlaylistMembershipUnavailable({ payload: { id } }) {
  if (!id || playback.auth_state !== "ready") return;
  if (playlistRefreshRequests.size) notifyPlaylistRefresh(id, { unavailable: true });
  if (route.name !== "playlist" || route.id !== id) return;
  verifiedPlaylist = null;
  detail.playlistMembershipUnavailable = true;
}

function refreshedRows(current, incoming) {
  if (current.length !== incoming.length || !current.every((t, i) => t.id === incoming[i]?.id && t.uri === incoming[i].uri)) return incoming;
  let rows = current;
  for (let i = 0; i < current.length; i++) {
    const into = current[i], from = incoming[i];
    if (REFRESHED_ROW_FIELDS.every((key) => into[key] === from[key])) continue;
    if (rows === current) rows = current.slice();
    const row = { ...into };
    for (const key of REFRESHED_ROW_FIELDS) row[key] = from[key];
    rows[i] = row;
  }
  return rows;
}

export async function initEvents() {
  if (bootstrapped) return;
  bootstrapped = true;
  presentation.name = await invoke("get_presentation").catch(() => null) || null;
  let stateEvents = 0, volumeEvents = 0, positionEvents = 0, sessionEvents = 0, libraryEvents = 0;

  const targets = [
    ["state", (e) => {
      if ("ready" in e.payload) stateEvents += 1;
      else if ("volume" in e.payload) volumeEvents += 1;
      applyPlayback(e.payload);
    }],
    ["playback-action-error", (e) => { ui.error = String(e.payload); }],
    ["position", (e) => {
      const position = Number(e.payload);
      if (!Number.isFinite(position)) return;
      positionEvents += 1;
      seekAuthorityGeneration += 1;
      playback.position_ms = Math.max(0, Math.round(position));
      anchorPlayhead(playback.position_ms, { heartbeat: true });
      syncPlayheadTicker(true);
    }],
    ["playlist", handlePlaylistRefresh],
    ["playlist_membership_verified", handlePlaylistMembershipVerified],
    ["playlist_membership_unavailable", handlePlaylistMembershipUnavailable],
    ["session", (e) => { sessionEvents += 1; applySession(e.payload); }],
    ["memberships_changed", (e) => { if (e.payload?.saved_tracks) savedTracksChanged(e.payload); }],
    ["library_cached", (e) => {
      if (libraryState.fresh) return;
      libraryEvents += 1;
      setLibrary(e.payload.playlists, { tree: e.payload.playlist_tree });
    }],
    ["library", (e) => {
      libraryEvents += 1;
      setLibrary(e.payload.playlists, { fresh: true, tree: e.payload.playlist_tree });
    }],
    ["playlist_summary", (e) => { if (applyPlaylistSummary(e.payload)) libraryEvents += 1; }],
  ];

  const results = await Promise.allSettled(targets.map(([event, handler]) => listen(event, handler)));
  const failures = results.flatMap((r, i) => (r.status === "rejected" ? [`"${targets[i][0]}" — ${describeWiringFailure(r.reason)}`] : []));
  if (failures.length > 0) ui.error = failures.join("; ");

  const stateAtPull = stateEvents, volumeAtPull = volumeEvents, positionAtPull = positionEvents;
  const sessionAtPull = sessionEvents, libraryAtPull = libraryEvents;
  api.getState().then((payload) => {
    applyInitialAppSettings(payload.settings);
    if (stateEvents === stateAtPull) {
      let snapshot = payload?.playback ?? payload;
      if (snapshot && (volumeEvents !== volumeAtPull || positionEvents !== positionAtPull || sessionEvents !== sessionAtPull)) {
        snapshot = { ...snapshot };
        if (volumeEvents !== volumeAtPull) snapshot.volume = playback.volume;
        if (positionEvents !== positionAtPull) snapshot.position_ms = playback.position_ms;
        if (sessionEvents !== sessionAtPull) {
          snapshot.auth_state = playback.auth_state;
          snapshot.username = playback.username;
        }
      }
      applyPlayback(snapshot);
    }
    if (Array.isArray(payload?.playlists) && (libraryEvents === libraryAtPull || (payload.library_fresh === true && !libraryState.fresh))) {
      setLibrary(payload.playlists, { fresh: payload.library_fresh === true, tree: payload.playlist_tree });
    }
  }).catch(() => {});
}
