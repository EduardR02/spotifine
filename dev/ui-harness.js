/**
 * Browser UI harness without the Tauri shell.
 * Supports `?real` (owner account), `?mac`, `?presentation` and `?resume-queue` (membership edge cases).
 * Use `?legacy-keys-refused` to exercise the playback error's Soloist switch.
 */
import { findFolder, insertFirst, moveItem, removeFolder, removePlaylist, renameFolder } from "../src/lib/library-tree.js";

const calls = [];
window.__calls = calls;
window.__clearCalls = () => { calls.length = 0; };

let callbackId = 1;
let listenerId = 1;
const callbacks = new Map();
const callbackOnce = new Set();
const listeners = new Map();
const openShows = new Map();
let nextShowRid = 1;

function transformCallback(callback, once = false) {
  const id = callbackId++;
  callbacks.set(id, callback);
  if (once) callbackOnce.add(id);
  return id;
}

function unregisterCallback(id) {
  callbacks.delete(id);
  callbackOnce.delete(id);
  for (const [eventId, listener] of listeners) {
    if (listener.callbackId === id) listeners.delete(eventId);
  }
}

function runCallback(id, payload) {
  const callback = callbacks.get(id);
  if (typeof callback !== "function") return false;
  callback(payload);
  if (callbackOnce.has(id)) unregisterCallback(id);
  return true;
}

function registerListener(event, handlerId) {
  const id = listenerId++;
  listeners.set(id, { event, callbackId: handlerId });
  return id;
}

function unregisterListener(event, eventId, handlerId) {
  const listener = listeners.get(eventId);
  if (listener && (!event || listener.event === event)) listeners.delete(eventId);
  if (handlerId != null) unregisterCallback(handlerId);
  return null;
}

function emit(event, payload) {
  let delivered = 0;
  for (const [id, listener] of listeners) {
    if (listener.event === event && runCallback(listener.callbackId, { event, id, payload })) delivered += 1;
  }
  return delivered;
}
window.__emit = emit;

const clone = (value) => JSON.parse(JSON.stringify(value));

function makeTracks(n, offset = 0) {
  return Array.from({ length: n }, (_, i) => {
    const k = i + offset;
    return {
      id: `t${k}`, uri: `spotify:track:t${k}`, name: `Song ${k}`,
      artist_names: [`Artist ${k % 4}`], artist_ids: [`a${k % 4}`], artist_id: `a${k % 4}`,
      album_name: `Album ${k % 5}`, album_id: `al${k % 5}`,
      duration_ms: 180000 + k * 7000, added_at: Date.now() - k * 86400000, unavailable: false,
    };
  });
}

const fixtures = {
  playlists: [
    { id: "p1", name: "Road Trip", owner_id: "eduard", tracks_total: 12 },
    { id: "p2", name: "Deep Focus", owner_id: "eduard", tracks_total: 3 },
    { id: "p3", name: "Night Drive", owner_id: "eduard", tracks_total: 0 },
    { id: "p4", name: "Lo-fi Beats", owner_id: "spotify", owner: "Spotify", tracks_total: 40 },
    { id: "p5", name: "Gym Classics", owner_id: "eduard", tracks_total: 22 },
  ],
};
const recommendationsFixture = new URLSearchParams(location.search).has("recommendations") ? makeTracks(24, 100) : [];
const resumeQueueFixture = new URLSearchParams(location.search).has("resume-queue");

fixtures.episode = {
  show_id: "show1", show_name: "Listening Notes", description: "A short audio-only journey through city sounds.",
  published_at: Date.UTC(2026, 8, 20),
  track: {
    id: "ep1", uri: "spotify:episode:ep1", name: "A Walk Through the Night",
    artist_names: ["Listening Notes"], artist_ids: [], album_id: "show1",
    album_name: "Listening Notes", cover_url: "", duration_ms: 1820000,
    unavailable: false, unavailable_reason: null,
  },
};
fixtures.show = {
  id: "show1", uri: "spotify:show:show1", name: "Listening Notes",
  publisher: "Spotifine Radio", description: "Stories told entirely in sound.", cover_url: "",
  episodes: [
    fixtures.episode,
    { ...fixtures.episode, published_at: Date.UTC(2026, 8, 21),
      track: { ...fixtures.episode.track, id: "ep2", uri: "spotify:episode:ep2", name: "A Quiet Morning" } },
  ],
};
fixtures.profile = { username: "eduard", name: "Eduard", image_url: "", playlists: fixtures.playlists };
fixtures.playlistTree = [
  { kind: "folder", id: "f1", name: "Trips", children: [
    { kind: "playlist", id: "p1" },
    { kind: "folder", id: "f2", name: "Late drives", children: [{ kind: "playlist", id: "p3" }] },
  ] },
  { kind: "playlist", id: "p2" },
  { kind: "playlist", id: "p4" },
  { kind: "folder", id: "f3", name: "Workouts", children: [{ kind: "playlist", id: "p5" }] },
];
fixtures.savedShows = [
  { id: fixtures.show.id, uri: fixtures.show.uri, name: fixtures.show.name, publisher: fixtures.show.publisher, description: "", cover_url: "" },
  { id: "show2", uri: "spotify:show:show2", name: "Slow Science", publisher: "Field Recordings", description: "", cover_url: "" },
];
fixtures.playlistDetail = {
  id: "p1", name: "Road Trip", owner_id: "eduard", snapshot_id: "snap-1",
  tracks: makeTracks(12), rows_complete: true, membership_fresh: true, excluded_track_ids: [],
};
if (resumeQueueFixture) {
  const rows = fixtures.playlistDetail.tracks;
  rows.push({ ...rows[0] }, { ...rows[1], added_at: null }, {
    id: "missing", name: "Unavailable song", duration_ms: 0, unavailable: true,
  });
  fixtures.playlists[0].tracks_total = rows.length;
}
fixtures.sharedTrack = {
  ...makeTracks(1)[0], id: "3TxKtkCNR1yQARsvHxvNnP", uri: "spotify:track:3TxKtkCNR1yQARsvHxvNnP",
  name: "Shared Song", artist_names: ["Shared Artist"],
};

let catalogueTrackOffset = 200;
function catalogueRelease(id, name, year, trackCount, artists = ["Artist 1"]) {
  const offset = catalogueTrackOffset;
  catalogueTrackOffset += trackCount + 4;
  return {
    id, uri: `spotify:album:${id}`, name, artist_names: artists, artist_ids: [], cover_url: "", year,
    tracks: makeTracks(trackCount, offset).map((track) => ({
      ...track, album_name: name, album_id: id, artist_names: [artists[0]], artist_ids: ["ar1"], artist_id: "ar1",
    })),
  };
}
const cataloguePools = {
  albums: [
    catalogueRelease("al0", "Album 0", 2021, 8),
    catalogueRelease("al1", "Album 1", 2018, 10),
    catalogueRelease("al2", "Album 2", 2015, 9),
  ],
  singles: [catalogueRelease("sg0", "Single 0", 2023, 2), catalogueRelease("sg1", "Single 1", 2020, 1)],
  compilations: [catalogueRelease("cp0", "Compilation 0", 2019, 6, ["Artist 1", "Artist 2"])],
  appears_on: [catalogueRelease("ao0", "Appears On 0", 2022, 5), catalogueRelease("ao1", "Appears On 1", 2021, 4)],
};
fixtures.album = cataloguePools.albums[0];

fixtures.artist = {
  id: "ar1", uri: "spotify:artist:ar1", name: "Artist 1", cover_url: "",
  top_tracks: makeTracks(10),
  releases: {
    albums: cataloguePools.albums.slice(0, 2).map(({ tracks: _, ...r }) => r),
    singles: [], compilations: [], appears_on: [],
  },
  release_counts: { albums: 3, singles: 2, compilations: 1, appears_on: 2 },
  releases_next_offset: null,
  overview: {
    biography: "A fixture artist for layout and visual inspection.",
    header_image_url: null,
    biography_images: [
      { url: "/dev/gallery-landscape.svg", width: 640, height: 429 },
      { url: "/dev/gallery-portrait.svg", width: 800, height: 1000 },
      { url: "/dev/gallery-panorama.svg", width: 1200, height: 500 },
    ],
    popularity: 72, followers: 1234567, monthly_listeners: 9876543, world_rank: 421, top_cities: [],
    popular_releases: cataloguePools.albums.slice(0, 2).map(({ tracks: _, ...r }) => r),
    related_artists: [], discovered_on: [], artist_playlists: [], artist_pick: null,
  },
};
fixtures.songwriterPlaylist = {
  playlist: {
    id: "sw-written", uri: "spotify:playlist:sw-written", name: "Written by Artist 1",
    description: "The official songwriting playlist.", owner: "Spotify", owner_id: "spotify",
    cover_url: "", cover_urls: [], collaborative: false, tracks_total: 37,
    snapshot_id: "snap-sw-written", last_played: null, last_activity: null,
  },
  tracks: makeTracks(10, 100),
};

const followedArtists = [
  { id: "ar1", uri: "spotify:artist:ar1", name: "Artist 1", cover_url: "/dev/gallery-portrait.svg" },
  { id: "ar2", uri: "spotify:artist:ar2", name: "Artist 2", cover_url: "" },
  { id: "fa1", uri: "spotify:artist:fa1", name: "Conrad.", cover_url: "/dev/gallery-landscape.svg" },
  { id: "fa2", uri: "spotify:artist:fa2", name: "The Sundown Committee", cover_url: "" },
  { id: "fa3", uri: "spotify:artist:fa3", name: "Marguerite Fontaine-Delacroix", cover_url: "/dev/gallery-panorama.svg" },
];

/* Compact deterministic multi-day history fixture with a silent-day gap. */
fixtures.history = (() => {
  const tracks = makeTracks(20);
  const now = Date.now(), DAY = 86_400_000;
  const days = [0, 1, 2, 5, 6];
  const rows = [];
  for (const d of days) {
    for (let i = 0; i < 8; i++) {
      const track = tracks[(d * 5 + i) % tracks.length];
      rows.push({
        track_id: track.id, started_at: now - d * DAY - i * 420_000,
        ms_played: i % 3 === 0 ? Math.floor(track.duration_ms * 0.4) : track.duration_ms,
        completed: i % 3 !== 0, context: i % 2 === 0 ? "playlist:p1" : "album:al1", track,
      });
    }
  }
  return rows.sort((a, b) => b.started_at - a.started_at);
})();

let folderSerial = 0;
const playlistTracks = new Map([["p1", fixtures.playlistDetail.tracks], ["p2", makeTracks(3, 12)], ["p3", []]]);
const playlistNames = new Map(fixtures.playlists.map((p) => [p.id, p.name]));
const memberships = new Map();
for (const track of fixtures.playlistDetail.tracks) memberships.set(track.id, new Set(["p1"]));
memberships.get("t0").add("liked");
const playlistExclusions = new Map([["p1", fixtures.playlistDetail.excluded_track_ids]]);
const edits = new Map();

function findTrack(value) {
  const id = String(value ?? "").replace("spotify:track:", "");
  for (const tracks of playlistTracks.values()) {
    const found = tracks.find((track) => track.id === id || track.uri === value);
    if (found) return found;
  }
  return null;
}

function trackFromQueueItem(item) {
  if (typeof item === "object" && item) return item;
  const known = findTrack(item);
  if (known) return known;
  const id = String(item || "queued").replace("spotify:track:", "");
  return { ...makeTracks(1)[0], id, uri: `spotify:track:${id}`, name: `Queued ${id}` };
}

function contextTracks(tracks, context = "playlist:p1") {
  return tracks.map((track) => ({ ...track, context: track.context || context }));
}

function detailFor(id) {
  if (id === "p1") return fixtures.playlistDetail;
  return {
    id, name: playlistNames.get(id) || id, owner_id: "eduard", snapshot_id: `snap-${id}`,
    tracks: playlistTracks.get(id) || [], rows_complete: !resumeQueueFixture || id !== "p2", membership_fresh: true,
    excluded_track_ids: playlistExclusions.get(id) ?? [],
  };
}

function emitPlaylistSummary(id) {
  const playlist = fixtures.playlists.find((item) => item.id === id);
  if (!playlist) return;
  playlist.tracks_total = (playlistTracks.get(id) || []).length;
  emit("playlist_summary", clone(playlist));
}

function binaryWaveform(trackId, durationMs) {
  const duration = Math.max(1, Math.min(300_000, Math.ceil(Number(durationMs) || 180_000)));
  const idBytes = new TextEncoder().encode(String(trackId ?? "t0"));
  const peaksOffset = (16 + idBytes.length + 3) & ~3;
  const buf = new ArrayBuffer(peaksOffset + duration * 4);
  const view = new DataView(buf);
  const bytes = new Uint8Array(buf);
  bytes.set([0x53, 0x46, 0x57, 0x46], 0); // "SFWF"
  view.setUint32(4, duration, true);
  view.setUint32(8, duration, true);
  view.setUint16(12, 1, true);
  view.setUint16(14, idBytes.length, true);
  bytes.set(idBytes, 16);
  const peaks = new Int16Array(buf, peaksOffset, duration * 2);
  for (let i = 0; i < duration; i++) {
    const t = i / duration;
    const hi = Math.min(32767, Math.max(0, Math.round((Math.sin(t * 61) * 0.3 + Math.sin(t * 17.3) * 0.45 + 0.55) * 30000)));
    peaks[i * 2] = -Math.round(hi * 0.75);
    peaks[i * 2 + 1] = hi;
  }
  return buf;
}

const isEpisode = (uri) => String(uri ?? "").startsWith("spotify:episode:");
function applyKindSpeed() {
  if (playback.output_device_id) return;
  playback.playback_speed = isEpisode(playback.current_uri) ? playback.episode_speed : playback.track_speed;
  playback.audible_playback_speed = playback.playback_speed;
}

const playback = {
  ready: true, auth_state: "ready", auth_url: "", playing: true, preview: false,
  output_device_id: "", output_device_name: "", username: "eduard",
  position_ms: 45000, duration_ms: fixtures.playlistDetail.tracks[0].duration_ms,
  volume: 70, shuffle: false, repeat: "off",
  playback_speed: 1, track_speed: 1, episode_speed: 1, audible_playback_speed: 1,
  current_index: 0, current_uri: fixtures.playlistDetail.tracks[0].uri,
  queue: contextTracks(fixtures.playlistDetail.tracks), preload_uri: "", error: "",
};

let queueRevision = 1, orderRevision = 1, emittedQueueRevision = 0, emittedOrderRevision = 0;
let queueIdentity = "", heldOrder = [], playlistInstall = null, shuffleBag = [];
let priorityQueue = [], priorityRows = new Set(), contextAnchor = null;
let activePlaylistRun = "", activePlaylistRanks = [], detourContext = "", shuffleSerial = 0;
const savedPlaylistRuns = new Map();
const runKey = (context) => `${playback.username}\0${context}`;
const occurrenceKey = (uri, addedAt) => JSON.stringify([uri, addedAt ?? null]);
const trackOccurrence = (track) => occurrenceKey(track.uri, track.added_at);

function parkPlaylistRun() {
  if (!activePlaylistRun) return;
  const context = activePlaylistRun;
  const ranks = activePlaylistRanks;
  activePlaylistRun = "";
  activePlaylistRanks = [];
  if (!playback.shuffle) return;
  const key = runKey(context);
  savedPlaylistRuns.delete(key);
  savedPlaylistRuns.set(key, {
    queue: playback.queue.slice(), ranks: ranks.slice(), index: playback.current_index, repeat: playback.repeat,
    position: playback.position_ms, bag: shuffleBag.slice(),
  });
  if (savedPlaylistRuns.size > 10) savedPlaylistRuns.delete(savedPlaylistRuns.keys().next().value);
}

function playlistQueueStatus(playlistId) {
  if (playback.output_device_id || !playback.username) return "none";
  const context = `playlist:${playlistId}`;
  if (activePlaylistRun === context) return "active";
  if (savedPlaylistRuns.has(runKey(context))) return "saved";
  return detourContext === context ? "detour" : "none";
}

function installQueue(rows, index, startPaused = false, forceShuffle = false) {
  parkPlaylistRun();
  if (forceShuffle) {
    shuffleSerial++;
    playback.shuffle = true;
  }
  playlistInstall = null;
  detourContext = "";
  priorityQueue = [];
  priorityRows = new Set();
  contextAnchor = null;
  playback.queue = rows;
  queueIdentity = null;
  setCurrent(index);
  playback.playing = !startPaused;
  playback.preview = false;
  redrawShuffleBag();
}

function resumePlaylistQueue({ playlistId, members }) {
  if (playlistQueueStatus(playlistId) !== "saved") throw new Error("No saved playlist queue to resume here.");
  const context = `playlist:${playlistId}`, key = runKey(context), saved = savedPlaylistRuns.get(key);
  const counts = members && new Map();
  if (counts) {
    for (const [uri, addedAt] of members) {
      const occurrence = occurrenceKey(uri, addedAt);
      counts.set(occurrence, (counts.get(occurrence) ?? 0) + 1);
    }
  }
  const rows = [], ranks = [], indices = [];
  for (const [i, track] of saved.queue.entries()) {
    const rank = saved.ranks?.[i] ?? null;
    if (counts && rank !== null) {
      const occurrence = trackOccurrence(track), total = counts.get(occurrence) ?? 0;
      if (rank >= total) continue;
    }
    if (track.unavailable || (playlistExclusions.get(playlistId) ?? []).includes(track.id)) continue;
    indices[i] = rows.length;
    rows.push(track);
    ranks.push(rank);
  }
  const bag = saved.bag.map((i) => indices[i]).filter((i) => i !== undefined);
  const retained = indices[saved.index] !== undefined;
  const index = indices[saved.index] ?? bag.pop();
  if (index === undefined) throw new Error("No songs remain in the saved playlist queue.");
  savedPlaylistRuns.delete(key);
  installQueue(rows, index);
  activePlaylistRun = context;
  activePlaylistRanks = ranks;
  playback.shuffle = true;
  playback.repeat = saved.repeat;
  playback.position_ms = retained ? saved.position : 0;
  shuffleBag = bag;
  emitState();
  return null;
}

function playOnlyTrack(track, context) {
  if (playback.output_device_id || !track?.uri?.startsWith("spotify:track:") || track.unavailable) {
    throw new Error("This song can only be played on this computer.");
  }
  installQueue(contextTracks([track], context), 0);
  detourContext = context;
  emitState();
  return null;
}

function jumpPlaylistRow(index) {
  setCurrent(index);
  shuffleBag = shuffleBag.filter((i) => i !== index);
  playback.playing = true;
  playback.preview = false;
  emitState(true);
}

function queueRowEligible(index) {
  const track = playback.queue[index];
  if (!track || track.unavailable) return false;
  const ctx = String(track.context ?? "");
  if (!ctx.startsWith("playlist:")) return true;
  return !(playlistExclusions.get(ctx.slice(9)) ?? []).includes(String(track.id));
}

function redrawShuffleBag() {
  shuffleBag = [];
  if (!playback.shuffle) return;
  for (let i = 0; i < playback.queue.length; i++) {
    if (i !== playback.current_index && !priorityRows.has(i) && queueRowEligible(i)) shuffleBag.push(i);
  }
  for (let i = shuffleBag.length - 1; i > 0; i--) {
    const j = (i * 7 + 3 + shuffleSerial) % (i + 1);
    [shuffleBag[i], shuffleBag[j]] = [shuffleBag[j], shuffleBag[i]];
  }
}

function spliceIntoShuffleBag(index) {
  if (!playback.shuffle || index === playback.current_index || priorityRows.has(index) || !queueRowEligible(index) || shuffleBag.includes(index)) return;
  shuffleBag.splice(Math.floor(shuffleBag.length / 2), 0, index);
}

function upcomingWithPriority() {
  const cur = playback.current_index;
  const prio = priorityQueue.filter((i) => i !== cur && queueRowEligible(i));
  const out = [...prio];
  if (!(cur >= 0)) {
    for (let i = 0; i < playback.queue.length; i++) if (!priorityRows.has(i) && queueRowEligible(i)) out.push(i);
    return { upcoming: out, priorityCount: prio.length };
  }
  if (playback.shuffle) {
    for (let k = shuffleBag.length - 1; k >= 0; k--) {
      const i = shuffleBag[k];
      if (!priorityRows.has(i) && queueRowEligible(i)) out.push(i);
    }
    return { upcoming: out, priorityCount: prio.length };
  }
  const start = Math.min(contextAnchor ?? (cur + 1), playback.queue.length);
  for (let i = start; i < playback.queue.length; i++) if (!priorityRows.has(i) && queueRowEligible(i)) out.push(i);
  if (playback.repeat === "context") for (let i = 0; i < start; i++) if (!priorityRows.has(i) && queueRowEligible(i)) out.push(i);
  return { upcoming: out, priorityCount: prio.length };
}

function upcomingIndices() {
  return upcomingWithPriority().upcoming;
}

function remapAfterRemove(removedIndices) {
  const removed = new Set(removedIndices.filter((i) => i >= 0 && i < playback.queue.length));
  if (!removed.size) return;
  const sorted = [...removed].sort((a, b) => a - b);
  const remap = (i) => {
    if (removed.has(i)) return -1;
    let shift = 0;
    for (const r of sorted) if (r < i) shift++;
    return i - shift;
  };
  playback.queue = playback.queue.filter((_, i) => !removed.has(i));
  if (activePlaylistRun) activePlaylistRanks = activePlaylistRanks.filter((_, i) => !removed.has(i));
  priorityQueue = priorityQueue.map(remap).filter((i) => i >= 0);
  priorityRows = new Set([...priorityRows].map(remap).filter((i) => i >= 0));
  shuffleBag = shuffleBag.map(remap).filter((i) => i >= 0);
  if (contextAnchor != null) {
    let shift = 0;
    for (const r of sorted) if (r < contextAnchor) shift++;
    contextAnchor = Math.max(0, Math.min(playback.queue.length, contextAnchor - shift));
  }
  if (removed.has(playback.current_index)) {
    setCurrent(Math.min(playback.current_index, Math.max(0, playback.queue.length - 1)), false);
  } else if (playback.current_index >= 0) {
    playback.current_index = remap(playback.current_index);
  }
}

function remapIndexMove(i, from, to) {
  if (i === from) return to;
  if (from < i && to >= i) return i - 1;
  if (from > i && to <= i) return i + 1;
  return i;
}

function moveQueueRow(from, to) {
  if (!playback.queue[from] || to < 0 || to >= playback.queue.length || from === to) return;
  playback.queue.splice(to, 0, playback.queue.splice(from, 1)[0]);
  if (activePlaylistRun) activePlaylistRanks.splice(to, 0, activePlaylistRanks.splice(from, 1)[0]);
  if (playback.current_index >= 0) playback.current_index = remapIndexMove(playback.current_index, from, to);
  priorityQueue = priorityQueue.map((i) => remapIndexMove(i, from, to));
  priorityRows = new Set([...priorityRows].map((i) => remapIndexMove(i, from, to)));
  shuffleBag = shuffleBag.map((i) => remapIndexMove(i, from, to));
  if (contextAnchor != null) {
    if (from < contextAnchor && to >= contextAnchor) contextAnchor -= 1;
    else if (from >= contextAnchor && to < contextAnchor) contextAnchor += 1;
  }
}

function setCurrent(index, resetPosition = true) {
  if (!playback.queue.length) {
    Object.assign(playback, { current_index: 0, current_uri: null, duration_ms: 0 });
    if (resetPosition) playback.position_ms = 0;
    return;
  }
  playback.current_index = ((index % playback.queue.length) + playback.queue.length) % playback.queue.length;
  const cur = playback.queue[playback.current_index];
  if (cur.uri !== playback.current_uri) playback.preload_uri = "";
  playback.current_uri = cur.uri;
  playback.duration_ms = findTrack(cur.uri)?.duration_ms ?? cur.duration_ms ?? 0;
  if (resetPosition) playback.position_ms = 0;
  applyKindSpeed();
}

function snapshot(rowsRetained = false) {
  if (!rowsRetained) {
    const identity = JSON.stringify(playback.queue);
    if (identity !== queueIdentity) { queueIdentity = identity; queueRevision += 1; }
  }
  const { upcoming, priorityCount } = upcomingWithPriority();
  if (upcoming.length !== heldOrder.length || upcoming.some((row, i) => row !== heldOrder[i])) {
    heldOrder = upcoming; orderRevision += 1;
  }
  return {
    ...clone(rowsRetained ? { ...playback, queue: undefined } : playback),
    context: playback.queue[playback.current_index]?.context ?? "",
    queue_revision: queueRevision, order_revision: orderRevision, upcoming, priority_count: priorityCount,
  };
}

function emitState(rowsRetained = false) {
  const state = snapshot(rowsRetained && emittedQueueRevision === queueRevision);
  if (queueRevision === emittedQueueRevision) delete state.queue;
  if (orderRevision === emittedOrderRevision) delete state.upcoming;
  emittedQueueRevision = queueRevision;
  emittedOrderRevision = orderRevision;
  emit("state", state);
}

function playPlaylistRow({ selection, index, context, automaticStart, forceShuffle, occurrences }, installRows) {
  const reused = !!selection.reuse;
  if (reused && !playback.output_device_id && automaticStart) return null;
  if (reused && (!playlistInstall || playlistInstall.receipt.install !== selection.reuse.install ||
      selection.reuse.revision !== queueRevision || playlistInstall.rows !== playback.queue ||
      playlistInstall.context !== context || playlistInstall.username !== playback.username ||
      playlistInstall.output !== playback.output_device_id)) return null;
  const rows = reused ? playback.queue : selection.rows;
  if (!rows[index]) throw new Error("queue index is out of range");

  if (activePlaylistRun === context && !automaticStart && !forceShuffle) {
    const identity = trackOccurrence(rows[index]);
    let rank = Array.isArray(occurrences) ? occurrences[index] : 0;
    if (!Array.isArray(occurrences)) {
      for (let i = 0; i < index; i++) if (trackOccurrence(rows[i]) === identity) rank++;
    }
    const at = reused ? index : playback.queue.findIndex((track, i) =>
      trackOccurrence(track) === identity && (activePlaylistRanks[i] === rank));
    if (at >= 0) jumpPlaylistRow(at);
    else playOnlyTrack(rows[index], context);
    return { receipt: reused ? playlistInstall.receipt : null, queue_revision: queueRevision };
  }

  const willTrackRun = !playback.output_device_id && context.startsWith("playlist:");
  const nextRows = reused ? rows : installRows(rows, context);
  const eligible = automaticStart ? nextRows.findIndex((row, i) => i >= index && !row.unavailable &&
    !(playlistExclusions.get(context.slice(9)) ?? []).includes(row.id)) : index;
  if (eligible < 0) throw new Error("No playable songs in this playlist.");
  if (reused) {
    setCurrent(eligible);
    playback.playing = true;
    playback.preview = false;
    redrawShuffleBag();
    emitState(true);
    return { receipt: playlistInstall.receipt, queue_revision: queueRevision };
  }
  installQueue(nextRows, eligible, false, forceShuffle);
  if (willTrackRun) {
    activePlaylistRun = context;
    if (Array.isArray(occurrences) && occurrences.length === nextRows.length) {
      activePlaylistRanks = occurrences.slice();
    } else {
      const counts = new Map();
      activePlaylistRanks = nextRows.map((track) => {
        const key = trackOccurrence(track);
        const r = counts.get(key) ?? 0;
        counts.set(key, r + 1);
        return r;
      });
    }
    savedPlaylistRuns.delete(runKey(context));
  }
  emitState();
  playlistInstall = {
    rows: playback.queue, context, username: playback.username, output: playback.output_device_id,
    receipt: { install: crypto.randomUUID(), revision: queueRevision },
  };
  return { receipt: playlistInstall.receipt, queue_revision: queueRevision };
}

function trackCreditsPayload(id) {
  const n = Number(String(id).replace(/\D/g, "")) || 0;
  const p = (name, subroles) => ({ id: `c${n}-${name}`, uri: `spotify:artist:${name}`, url: `https://artists.spotify.com/songwriter/${name}`, name, subroles });
  return {
    track_uri: `spotify:track:${id}`, track_name: `Song ${n}`,
    groups: [
      { title: "Performer", contributors: [p("Main Artist", ["Main Vocalist"]), p("Featured Artist", ["Featured Vocalist"])] },
      { title: "Writer", contributors: [p("Author One", ["Lyricist", "Composer"])] },
      { title: "Producer", contributors: [p("Producer One", ["Producer"])] },
    ],
    source: "Universal Music Publishing Group",
  };
}

function trackLyricsPayload(id) {
  const n = Number(String(id).replace(/\D/g, "")) || 0;
  if (n % 7 === 6) return null;
  if (n % 7 === 5) {
    return {
      sync_type: "UNSYNCED",
      provider: "Musixmatch",
      is_rtl: false,
      lines: [
        { start_time_ms: 0, words: "Midnight hums along the avenue" },
        { start_time_ms: 0, words: "Streetlights painting glass in silver blue" },
        { start_time_ms: 0, words: "Hold the quiet till the morning breaks" },
        { start_time_ms: 0, words: "Every shadow bends and slowly wakes" },
      ],
    };
  }
  return {
    sync_type: "LINE_SYNCED",
    provider: "Musixmatch",
    is_rtl: false,
    lines: [
      { start_time_ms: 4_000, words: "City lights dissolve into the rain" },
      { start_time_ms: 11_500, words: "Footsteps echo down an empty lane" },
      { start_time_ms: 19_200, words: "Half a melody still hangs in the air" },
      { start_time_ms: 27_000, words: "Like a photograph we left somewhere" },
      { start_time_ms: 35_000, words: "♪" },
      { start_time_ms: 44_500, words: "Turn the dial until the static clears" },
      { start_time_ms: 52_800, words: "Every chorus carrying the years" },
      { start_time_ms: 61_000, words: "We were chasing colour through the dark" },
      { start_time_ms: 69_400, words: "Waiting for a quiet little spark" },
      { start_time_ms: 78_200, words: "Hold on to the cadence in the room" },
      { start_time_ms: 87_000, words: "Let the bassline carry us past noon" },
      { start_time_ms: 96_500, words: "♪" },
      { start_time_ms: 108_000, words: "Slowly now the harbour lights come round" },
      { start_time_ms: 118_000, words: "Every heavy thought is settling down" },
      { start_time_ms: 129_000, words: "Nothing left to hurry, nowhere left to run" },
      { start_time_ms: 141_000, words: "Just the steady shimmer of the rising sun" },
    ],
  };
}

const settings = {
  audio_cache_limit_mb: 1024, animated_canvas: true, devices_enabled: true,
  launch_at_login: false, start_minimized: false, minimize_to_tray: false, normalisation: false,
  spotify_listening_enabled: true, playback_backend: "builtin", soloist_quality: "auto", freshness_shuffle: false,
  audio_output_device: null, remember_device_volume: false, device_volumes: {},
};
const localAudioOutputs = [
  { id: "Speakers (Realtek Audio)", name: "Speakers (Realtek Audio)", is_default: true },
  { id: "Headphones (USB DAC)", name: "Headphones (USB DAC)", is_default: false },
];
const resolveLocalAudioKey = (selected) => {
  if (selected && localAudioOutputs.some((d) => d.id === selected)) return selected;
  return localAudioOutputs.find((d) => d.is_default)?.id ?? null;
};
const soloistStatus = {
  supported: true, enabled: false, installed: false, version: "",
  has_api_key: false, state: "off", logged_in: false, is_active: false,
  device_name: "Spotifine", stream_quality: "", error: "",
};
const personalStatus = {
  client_id: "00000000000000000000000000000000", connected: true, account_id: "eduard",
  devices_authorized: true, authorization_pending: false, error: null,
};
const outputDevices = [
  { id: "remote-1", name: "Living room speaker", type: "Speaker", is_active: true, is_restricted: false, is_private_session: false, volume_percent: 65, supports_volume: true },
  { id: "remote-2", name: "Kitchen display", type: "Computer", is_active: false, is_restricted: false, is_private_session: false, volume_percent: 30, supports_volume: true },
];
const personalFollows = new Set(["spotify:artist:ar1"]);
const playlistIdFrom = (args) => args.playlistId ?? args.playlist_id ?? args.id ?? "p1";
const legacyKeysRefused = new URLSearchParams(location.search).has("legacy-keys-refused");

window.__fixtures = fixtures;
const mock = {
  invoke: async (cmd, args = {}) => {
    if (legacyKeysRefused && cmd === "play" && settings.playback_backend === "builtin" && !playback.output_device_id) {
      const error = "Spotify refused legacy playback keys for this track.";
      emit("playback-action-error", error);
      throw new Error(error);
    }
    if ((playback.output_device_id || settings.playback_backend === "soloist") && ["set_playback_speed", "preview_track_edit", "restore_preview"].includes(cmd)) {
      const error = playback.output_device_id
        ? "Playback speed and track-editor previews require This computer; Spotify devices play original audio"
        : "Playback speed and song edits require the Built-in playback engine";
      emit("playback-action-error", error);
      throw new Error(error);
    }
    switch (cmd) {
      case "plugin:event|listen": return registerListener(args.event, args.handler ?? args.handlerId);
      case "plugin:event|unlisten":
      case "plugin:event|remove_listener": return unregisterListener(args.event, args.eventId, args.handler ?? args.handlerId);
      case "get_state":
        return { playback: snapshot(), playlists: clone(fixtures.playlists), playlist_tree: clone(fixtures.playlistTree), settings: clone(settings), me_id: "eduard" };
      case "get_track_playlists": {
        const track = findTrack(args.uri ?? args.trackId);
        return (track ? [...(memberships.get(track.id) || [])] : []).map((id) => ({ id, name: id === "liked" ? "Liked Songs" : playlistNames.get(id) || id }));
      }
      case "search":
        if (!/podcast|episode|listening|night/i.test(String(args.query ?? ""))) {
          return { top: null, tracks: [], albums: [], artists: [], playlists: [], shows: [], episodes: [] };
        }
        return {
          top: { kind: "show", ...clone(fixtures.show), episodes: undefined },
          tracks: [], albums: [], artists: [], playlists: [],
          shows: [{ ...clone(fixtures.show), episodes: undefined }], episodes: [clone(fixtures.episode)],
        };
      case "browse_show": {
        const { episodes, ...header } = fixtures.show;
        const rid = nextShowRid++;
        openShows.set(rid, fixtures.show);
        return { ...clone(header), episode_count: episodes.length, rid };
      }
      case "show_episode_index": return openShows.get(args.rid).episodes.map((e) => [e.track.name, e.published_at, !e.track.unavailable]);
      case "search_show_episodes": return openShows.get(args.rid).episodes.flatMap((e, i) => [e.track.name, e.description].some((s) => (s ?? "").toLowerCase().includes(args.query)) ? [i] : []);
      case "show_episode_rows": return { episodes: args.indices.map((i) => clone(openShows.get(args.rid).episodes[i])) };
      case "play_show_episodes": {
        const show = openShows.get(args.rid);
        return mock.invoke("play_queue", { queue: args.indices.map((i) => show.episodes[i].track), index: args.index, context: `show:${show.id}` });
      }
      case "close_show": openShows.delete(args.rid); return null;
      case "browse_episode": return clone(fixtures.show.episodes.find((e) => e.track.id === args.id) ?? fixtures.episode);
      case "browse_profile": return clone(args.username === "eduard" ? fixtures.profile : { username: args.username, name: "Another Listener", image_url: "", playlists: [fixtures.playlists[1]] });
      case "personal_api_status": return clone(personalStatus);
      case "soloist_status": return clone(soloistStatus);
      case "set_playback_backend": {
        settings.playback_backend = args.backend === "soloist" ? "soloist" : "builtin";
        soloistStatus.enabled = settings.playback_backend === "soloist";
        if (soloistStatus.enabled) {
          soloistStatus.state = soloistStatus.has_api_key ? "ready" : "setup_required";
          soloistStatus.logged_in = soloistStatus.has_api_key;
        } else {
          soloistStatus.state = "off";
          soloistStatus.logged_in = false;
          soloistStatus.is_active = false;
        }
        emit("soloist-status", clone(soloistStatus));
        return { settings: clone(settings), soloist: clone(soloistStatus) };
      }
      case "soloist_set_api_key":
        soloistStatus.has_api_key = true;
        if (soloistStatus.enabled) { soloistStatus.installed = true; soloistStatus.state = "needs_pairing"; }
        emit("soloist-status", clone(soloistStatus));
        return clone(soloistStatus);
      case "soloist_clear_api_key":
        Object.assign(soloistStatus, { has_api_key: false, logged_in: false, is_active: false, state: soloistStatus.enabled ? "setup_required" : "off" });
        emit("soloist-status", clone(soloistStatus));
        return clone(soloistStatus);
      case "soloist_install_or_update":
        soloistStatus.installed = true;
        if (soloistStatus.enabled && soloistStatus.has_api_key) soloistStatus.state = "needs_pairing";
        emit("soloist-status", clone(soloistStatus));
        return { status: clone(soloistStatus), updated: false, message: "Already on the latest version." };
      case "soloist_reset_session":
        soloistStatus.installed = true;
        soloistStatus.logged_in = false;
        soloistStatus.is_active = false;
        if (soloistStatus.enabled && soloistStatus.has_api_key) soloistStatus.state = "needs_pairing";
        emit("soloist-status", clone(soloistStatus));
        return clone(soloistStatus);
      case "personal_api_configure":
        personalStatus.client_id = args.clientId; personalStatus.connected = false;
        emit("personal-api-changed", clone(personalStatus)); return clone(personalStatus);
      case "personal_api_authorize":
        personalStatus.authorization_pending = true;
        emit("personal-api-changed", clone(personalStatus));
        return { url: "https://accounts.spotify.com/authorize?fixture=1" };
      case "personal_api_disconnect":
        Object.assign(playback, { output_device_id: "", output_device_name: "", playing: false });
        emitState();
        Object.assign(personalStatus, { connected: false, authorization_pending: false });
        emit("personal-api-changed", clone(personalStatus)); return clone(personalStatus);
      case "personal_api_contains": return args.uris.map((uri) => personalFollows.has(uri));
      case "personal_api_set_saved": {
        let liked = false;
        for (const uri of args.uris) {
          if (uri.startsWith("spotify:track:")) {
            const id = uri.slice(14);
            const set = memberships.get(id) ?? new Set();
            if (args.saved) set.add("liked"); else set.delete("liked");
            memberships.set(id, set); liked = true;
          } else if (args.saved) personalFollows.add(uri);
          else personalFollows.delete(uri);
        }
        if (liked) emit("memberships_changed", { saved_tracks: true, uris: args.uris, saved: args.saved });
        return null;
      }
      case "personal_api_devices":
        if (!settings.devices_enabled) throw new Error("Spotify devices are turned off in Settings");
        return { devices: clone(outputDevices), discovery_error: null };
      case "select_output": {
        if (args.deviceId && !settings.devices_enabled) throw new Error("Spotify devices are turned off in Settings");
        const device = args.deviceId ? outputDevices.find((d) => d.id === args.deviceId) : null;
        if (args.deviceId && (!device || device.is_restricted || !personalStatus.devices_authorized)) {
          throw new Error("Spotify device is unavailable or unauthorized");
        }
        if (device && !playback.output_device_id) parkPlaylistRun();
        playlistInstall = null;
        Object.assign(playback, { output_device_id: device?.id ?? "", output_device_name: device?.name ?? "", playback_speed: 1, audible_playback_speed: 1 });
        if (!device) playback.playing = false;
        emitState(); return null;
      }
      case "browse_saved_shows": return clone(fixtures.savedShows);
      case "create_folder": {
        const name = String(args.name ?? "").trim();
        if (!name) throw new Error("folder name must not be empty");
        const folder = { kind: "folder", id: `fx${String(++folderSerial).padStart(14, "0")}`, name, children: [], last_activity: Math.floor(Date.now() / 1000) };
        fixtures.playlistTree = insertFirst(fixtures.playlistTree, args.parent ?? null, clone(folder));
        return folder;
      }
      case "rename_folder": {
        if (!findFolder(fixtures.playlistTree, args.id)) throw new Error("That folder is no longer in your library.");
        fixtures.playlistTree = renameFolder(fixtures.playlistTree, args.id, String(args.name ?? "").trim());
        return null;
      }
      case "delete_folder": {
        if (!findFolder(fixtures.playlistTree, args.id)) throw new Error("That folder is no longer in your library.");
        const { tree, playlistIds } = removeFolder(fixtures.playlistTree, args.id);
        fixtures.playlistTree = tree;
        const gone = new Set(playlistIds);
        fixtures.playlists = fixtures.playlists.filter((p) => !gone.has(p.id));
        return null;
      }
      case "move_library_item": {
        const next = moveItem(fixtures.playlistTree, args.item, args.folder ?? null);
        if (next) fixtures.playlistTree = next;
        return null;
      }
      case "delete_playlist":
        fixtures.playlistTree = removePlaylist(fixtures.playlistTree, args.id);
        fixtures.playlists = fixtures.playlists.filter((p) => p.id !== args.id);
        return null;
      case "follow_playlist": {
        const row = { ...clone(args.playlist), last_activity: Math.floor(Date.now() / 1000) };
        fixtures.playlists = [row, ...fixtures.playlists.filter((p) => p.id !== row.id)];
        return row;
      }
      case "browse_artist": return clone(fixtures.artist);
      case "browse_artist_songwriter": return clone(fixtures.songwriterPlaylist);
      case "browse_track":
        if (args.id !== fixtures.sharedTrack.id) throw new Error("This song is no longer available on Spotify.");
        return clone(fixtures.sharedTrack);
      case "browse_album": return clone(fixtures.album);
      case "browse_artist_catalogue": {
        const wanted = Array.isArray(args.releaseTypes) && args.releaseTypes.length ? args.releaseTypes : ["albums", "singles", "compilations"];
        const pools = wanted.map((t) => cataloguePools[t]).filter(Array.isArray);
        const walk = [];
        for (let round = 0; ; round++) {
          let added = false;
          for (const pool of pools) if (round < pool.length) { walk.push(pool[round]); added = true; }
          if (!added) break;
        }
        const offset = Math.max(0, Number(args.offset ?? 0)), limit = Math.max(1, Number(args.limit ?? 4));
        return { releases: clone(walk.slice(offset, offset + limit)), total: walk.length, next_offset: offset + limit < walk.length ? offset + limit : null };
      }
      case "browse_playlist": return clone(detailFor(playlistIdFrom(args)));
      case "browse_playlist_recommendations": {
        const existing = new Set(detailFor(args.id).tracks.map((t) => t.uri));
        return { playlist_id: args.id, tracks: recommendationsFixture.filter((t) => !existing.has(t.uri)) };
      }
      case "browse_canvas":
        return { url: "https://res.cloudinary.com/demo/video/upload/ar_9:16,c_fill,w_720/samples/sea-turtle.mp4" };
      case "set_app_settings":
      case "set_settings":
        Object.assign(settings, args.settings ?? args); emit("settings", clone(settings)); return null;
      case "set_audio_cache_limit":
        settings.audio_cache_limit_mb = args.mb;
        return clone(settings);
      case "set_animated_canvas":
      case "set_launch_at_login":
      case "set_start_minimized":
      case "set_minimize_to_tray":
      case "set_normalisation":
      case "set_freshness_shuffle":
        settings[cmd.slice(4)] = Boolean(args.enabled);
        return clone(settings);
      case "set_soloist_quality":
        settings.soloist_quality = args.quality;
        return clone(settings);
      case "list_audio_output_devices":
        return clone(localAudioOutputs);
      case "set_audio_output_device": {
        const next = typeof args.device === "string" && args.device.trim() ? args.device.trim() : null;
        const outgoing = resolveLocalAudioKey(settings.audio_output_device);
        const incoming = resolveLocalAudioKey(next);
        settings.audio_output_device = next;
        if (settings.remember_device_volume && settings.playback_backend === "builtin" && !playback.output_device_id && outgoing !== incoming) {
          if (outgoing) settings.device_volumes[outgoing] = playback.volume;
          if (incoming) {
            if (typeof settings.device_volumes[incoming] === "number") {
              playback.volume = settings.device_volumes[incoming];
              emit("state", { volume: playback.volume });
            } else {
              settings.device_volumes[incoming] = playback.volume;
            }
          }
        }
        return clone(settings);
      }
      case "set_remember_device_volume": {
        settings.remember_device_volume = Boolean(args.enabled);
        if (settings.remember_device_volume && settings.playback_backend === "builtin" && !playback.output_device_id) {
          const activeKey = resolveLocalAudioKey(settings.audio_output_device);
          if (activeKey) settings.device_volumes[activeKey] = playback.volume;
        }
        return clone(settings);
      }
      case "set_spotify_listening_enabled":
        settings.spotify_listening_enabled = Boolean(args.enabled); return { settings: clone(settings), apply_error: null };
      case "set_devices_enabled":
        settings.devices_enabled = Boolean(args.enabled);
        if (!settings.devices_enabled && playback.output_device_id) {
          Object.assign(playback, { output_device_id: "", output_device_name: "", playing: false });
          emitState();
        }
        return clone(settings);
      case "enable_account_canvas": return false;
      case "get_history": {
        const needle = String(args.query ?? "").trim().toLowerCase();
        const sort = String(args.sort ?? "recent");
        const artistsOf = (r) => (r.track.artist_names ?? []).join(", ");
        let rows = needle ? fixtures.history.filter((r) => r.track.name.toLowerCase().includes(needle) || artistsOf(r).toLowerCase().includes(needle)) : fixtures.history.slice();
        if (sort === "oldest") rows.reverse();
        else if (sort === "title") rows.sort((a, b) => a.track.name.localeCompare(b.track.name) || b.started_at - a.started_at);
        else if (sort === "artist") rows.sort((a, b) => artistsOf(a).localeCompare(artistsOf(b)) || a.track.name.localeCompare(b.track.name));
        const offset = Math.max(0, Number(args.offset ?? 0)), limit = Math.max(1, Number(args.limit ?? 100));
        const entries = rows.slice(offset, offset + limit);
        return { entries: clone(entries), total: rows.length, recorded: fixtures.history.length, offset, next_offset: offset + entries.length < rows.length ? offset + entries.length : null };
      }
      case "get_track_waveform": return binaryWaveform(args.trackId ?? args.track_id, args.durationMs ?? args.duration_ms);
      case "get_track_edit": {
        const saved = edits.get(`${args.trackId ?? args.track_id}:${args.playlistId ?? args.playlist_id ?? "p1"}`);
        return saved ? clone(saved) : { definition: null, enabled: false };
      }
      case "save_track_edit": {
        const id = args.trackId ?? args.track_id, pid = args.playlistId ?? args.playlist_id ?? "p1";
        const definition = { track_id: id, duration_ms: args.durationMs ?? args.duration_ms ?? findTrack(id)?.duration_ms ?? 0, cuts: args.cuts ?? [], loop_range: args.loopRange ?? args.loop_range ?? null };
        edits.set(`${id}:${pid}`, { definition, enabled: edits.get(`${id}:${pid}`)?.enabled ?? true });
        return clone(definition);
      }
      case "delete_track_edit": edits.delete(`${args.trackId ?? args.track_id}:${args.playlistId ?? args.playlist_id ?? "p1"}`); return null;
      case "set_playlist_track_edit_enabled":
      case "toggle_track_edit": {
        const key = `${args.trackId ?? args.track_id}:${args.playlistId ?? args.playlist_id ?? "p1"}`;
        const cur = edits.get(key) || { definition: null, enabled: false };
        cur.enabled = args.enabled == null ? !cur.enabled : Boolean(args.enabled);
        edits.set(key, cur); return null;
      }
      case "preview_track_edit": {
        playlistInstall = null;
        const track = findTrack(args.trackId ?? args.track_id);
        if (track) Object.assign(playback, { preview: true, playing: true, current_uri: track.uri, duration_ms: track.duration_ms, position_ms: 0 });
        emitState(); return null;
      }
      case "add_playlist_tracks": {
        const id = playlistIdFrom(args), target = playlistTracks.get(id) || [];
        playlistTracks.set(id, target);
        const uris = [].concat(args.uris ?? args.trackUris ?? args.track_uris ?? []);
        let changed = false;
        for (const uri of uris) {
          const track = findTrack(uri);
          if (!track || target.some((item) => item.uri === track.uri)) continue;
          target.push(track);
          (memberships.get(track.id) ?? memberships.set(track.id, new Set()).get(track.id)).add(id);
          changed = true;
        }
        if (changed) { emit("memberships_changed", null); emit("playlist", clone(detailFor(id))); }
        emitPlaylistSummary(id); return null;
      }
      case "remove_playlist_tracks": {
        const id = playlistIdFrom(args), target = playlistTracks.get(id) || [];
        const wanted = new Set([].concat(args.uris ?? args.trackUris ?? args.track_uris ?? []));
        const kept = target.filter((t) => !wanted.has(t.uri) && !wanted.has(t.id));
        if (kept.length !== target.length) {
          playlistTracks.set(id, kept);
          if (id === "p1") fixtures.playlistDetail.tracks = kept;
          for (const uri of wanted) findTrack(uri) && memberships.get(findTrack(uri).id)?.delete(id);
          emit("memberships_changed", null); emit("playlist", clone(detailFor(id))); emitPlaylistSummary(id);
        }
        return null;
      }
      case "set_playlist_track_excluded": {
        const id = playlistIdFrom(args), tid = String(args.trackId ?? args.track_id ?? "");
        const list = playlistExclusions.get(id) ?? playlistExclusions.set(id, []).get(id);
        const at = list.indexOf(tid);
        if (args.excluded && at < 0) list.push(tid);
        else if (!args.excluded && at >= 0) list.splice(at, 1);
        emit("playlist", clone(detailFor(id))); emitState(); return null;
      }
      case "touch_playlist_activity": emit("playlist", clone(detailFor(playlistIdFrom(args)))); return null;
      case "reorder_playlist_tracks":
      case "reorder_playlist": {
        const id = playlistIdFrom(args), tracks = playlistTracks.get(id) || [];
        const from = Number(args.from ?? args.fromIndex), to = Number(args.to ?? args.toIndex);
        if (Number.isInteger(from) && Number.isInteger(to) && tracks[from] && to >= 0 && to < tracks.length) {
          tracks.splice(to, 0, tracks.splice(from, 1)[0]);
          emit("playlist", clone(detailFor(id))); emitPlaylistSummary(id);
        }
        return null;
      }
      case "play": playback.playing = true; playback.preview = false; emitState(); return null;
      case "pause": playback.playing = false; emitState(); return null;
      case "next": {
        const at = upcomingIndices()[0];
        if (at !== undefined) {
          const wasPrio = priorityQueue.includes(at);
          if (wasPrio) {
            if (contextAnchor == null && !priorityRows.has(playback.current_index)) {
              contextAnchor = playback.current_index + 1;
            }
            priorityQueue = priorityQueue.filter((i) => i !== at);
          } else {
            contextAnchor = null;
          }
          if (activePlaylistRun || detourContext) jumpPlaylistRow(at);
          else {
            shuffleBag = shuffleBag.filter((i) => i !== at);
            setCurrent(at);
            playback.playing = true;
            emitState();
          }
        } else if (activePlaylistRun || detourContext) {
          if (activePlaylistRun) {
            savedPlaylistRuns.delete(runKey(activePlaylistRun));
            activePlaylistRun = "";
          }
          playback.playing = false;
          emitState();
        } else {
          setCurrent(playback.current_index + 1);
          playback.playing = true;
          emitState();
        }
        return null;
      }
      case "previous": case "play_previous": setCurrent(playback.current_index - 1); playback.playing = true; emitState(); return null;
      case "seek": case "set_position": playback.position_ms = Number(args.positionMs ?? args.position_ms ?? 0); emitState(); return null;
      case "set_volume": {
        playback.volume = Math.max(0, Math.min(100, Number(args.percent ?? args.volume ?? 0)));
        if (settings.remember_device_volume && settings.playback_backend === "builtin" && !playback.output_device_id) {
          const activeKey = resolveLocalAudioKey(settings.audio_output_device);
          if (activeKey) settings.device_volumes[activeKey] = playback.volume;
        }
        emitState();
        return null;
      }
      case "set_shuffle": playback.shuffle = Boolean(args.enabled ?? args.shuffle); redrawShuffleBag(); emitState(); return null;
      case "set_repeat": playback.repeat = args.mode ?? args.repeat ?? "off"; emitState(); return null;
      case "set_playback_speed": playback[isEpisode(playback.current_uri) ? "episode_speed" : "track_speed"] = Number(args.speed ?? 1); applyKindSpeed(); emitState(); return null;
      case "play_playlist_row": return playPlaylistRow(args, (rows, ctx) => contextTracks(rows.map(trackFromQueueItem), ctx));
      case "playlist_queue_status": return playlistQueueStatus(args.playlistId);
      case "resume_playlist_queue": return resumePlaylistQueue(args);
      case "play_only_track": return playOnlyTrack(args.track, args.context);
      case "play_queue": {
        const input = args.queue ?? args.tracks ?? args.uris;
        const rows = Array.isArray(input) ? contextTracks(input.map(trackFromQueueItem), args.context ?? "") : playback.queue;
        installQueue(rows, Number(args.index ?? args.startIndex ?? 0), args.startPaused ?? args.start_paused);
        emitState(); return null;
      }
      case "play_queue_index": {
        const idx = Number(args.index ?? args.queueIndex ?? 0);
        if (priorityRows.has(idx)) {
          if (contextAnchor == null && !priorityRows.has(playback.current_index)) contextAnchor = playback.current_index + 1;
          priorityQueue = priorityQueue.filter((i) => i !== idx);
        } else {
          contextAnchor = null;
        }
        shuffleBag = shuffleBag.filter((i) => i !== idx);
        setCurrent(idx); playback.playing = true; emitState(); return null;
      }
      case "add_to_queue": case "add_queue": case "add_queue_item": {
        const start = playback.queue.length;
        playback.queue.push(...contextTracks([trackFromQueueItem(args.uri ?? args.trackUri ?? args.track)], args.context ?? ""));
        if (activePlaylistRun) activePlaylistRanks.push(null);
        else detourContext = "";
        priorityRows.add(start);
        priorityQueue.push(start);
        emitState(); return null;
      }
      case "add_queue_batch": {
        const items = Array.isArray(args.tracks) ? args.tracks : [];
        const start = playback.queue.length;
        playback.queue.push(...contextTracks(items.map(trackFromQueueItem), args.context ?? ""));
        for (let i = start; i < playback.queue.length; i++) {
          if (activePlaylistRun) activePlaylistRanks.push(null);
          if (args.background) spliceIntoShuffleBag(i);
          else { priorityRows.add(i); priorityQueue.push(i); }
        }
        if (!activePlaylistRun) detourContext = "";
        emitState(); return null;
      }
      case "play_next": {
        const start = playback.queue.length;
        playback.queue.push(...contextTracks([trackFromQueueItem(args.track ?? args.uri ?? args.trackUri)], args.context ?? ""));
        if (activePlaylistRun) activePlaylistRanks.push(null);
        else detourContext = "";
        priorityRows.add(start);
        priorityQueue.unshift(start);
        emitState(); return null;
      }
      case "play_next_batch": {
        const items = Array.isArray(args.tracks) ? args.tracks : [];
        const start = playback.queue.length;
        playback.queue.push(...contextTracks(items.map(trackFromQueueItem), args.context ?? ""));
        for (let i = playback.queue.length - 1; i >= start; i--) {
          if (activePlaylistRun) activePlaylistRanks.push(null);
          priorityRows.add(i);
          priorityQueue.unshift(i);
        }
        if (!activePlaylistRun) detourContext = "";
        emitState(); return null;
      }
      case "remove_queue": {
        const at = args.index != null ? Number(args.index) : playback.queue.findIndex((t) => t.uri === (args.uri ?? args.trackUri));
        if (at >= 0 && at < playback.queue.length) remapAfterRemove([at]);
        emitState(); return null;
      }
      case "remove_queue_batch": {
        if (Array.isArray(args.indices)) remapAfterRemove(args.indices.map(Number));
        emitState(); return null;
      }
      case "move_queue": case "reorder_queue": {
        playlistInstall = null;
        const from = Number(args.from ?? args.fromIndex), to = Number(args.to ?? args.toIndex);
        moveQueueRow(from, to);
        emitState(); return null;
      }
      case "move_upcoming": {
        playlistInstall = null;
        const from = Number(args.from), to = Number(args.to);
        const { upcoming, priorityCount } = upcomingWithPriority();
        if (from >= 0 && from < upcoming.length && to >= 0 && to < upcoming.length) {
          const moved = upcoming[from];
          const fromP = from < priorityCount;
          const toP = args.targetPriority != null ? Boolean(args.targetPriority) : to < priorityCount;
          if (fromP && toP) {
            const pf = priorityQueue.indexOf(moved), pt = priorityQueue.indexOf(upcoming[Math.min(to, priorityCount - 1)]);
            if (pf >= 0 && pt >= 0) priorityQueue.splice(pt, 0, priorityQueue.splice(pf, 1)[0]);
          } else if (!fromP && toP) {
            shuffleBag = shuffleBag.filter((i) => i !== moved);
            priorityRows.add(moved);
            if (to < priorityCount) {
              const pt = priorityQueue.indexOf(upcoming[to]);
              priorityQueue.splice(pt >= 0 ? pt : priorityQueue.length, 0, moved);
            } else {
              priorityQueue.push(moved);
            }
          } else if (fromP && !toP) {
            priorityQueue = priorityQueue.filter((i) => i !== moved);
            priorityRows.delete(moved);
            const bg = upcoming.slice(priorityCount);
            const slot = Math.max(0, to - Math.max(0, priorityCount - 1));
            if (playback.shuffle) {
              if (slot === 0 || !bg.length) shuffleBag.push(moved);
              else if (slot < bg.length) {
                const sp = shuffleBag.indexOf(bg[slot]);
                shuffleBag.splice(sp >= 0 ? sp + 1 : 0, 0, moved);
              } else shuffleBag.unshift(moved);
            } else if (bg.length) {
              const dest = slot < bg.length
                ? (moved < bg[slot] ? bg[slot] - 1 : bg[slot])
                : (moved < bg[bg.length - 1] ? bg[bg.length - 1] : bg[bg.length - 1] + 1);
              moveQueueRow(moved, dest);
            }
          } else if (playback.shuffle) {
            const sf = shuffleBag.indexOf(moved), st = shuffleBag.indexOf(upcoming[to]);
            if (sf >= 0 && st >= 0) shuffleBag.splice(st, 0, shuffleBag.splice(sf, 1)[0]);
          } else {
            const target = upcoming[to];
            const adj = moved < target ? target - 1 : target;
            moveQueueRow(moved, from < to ? adj + 1 : adj);
          }
        }
        emitState(); return null;
      }
      case "clear_upcoming": {
        playlistInstall = null;
        if (args.priorityOnly) {
          remapAfterRemove([...priorityQueue]);
        } else if (playback.current_index >= 0) {
          const cur = playback.current_index;
          const drop = new Set(priorityQueue);
          if (playback.shuffle) for (const i of shuffleBag) drop.add(i);
          else {
            const start = Math.min(contextAnchor ?? (cur + 1), playback.queue.length);
            for (let i = start; i < playback.queue.length; i++) drop.add(i);
            if (playback.repeat === "context") for (let i = 0; i < start; i++) drop.add(i);
          }
          drop.delete(cur);
          remapAfterRemove([...drop]);
          contextAnchor = null;
        } else {
          installQueue([], 0, true);
        }
        emitState(); return null;
      }
      case "clear_queue": installQueue([], 0, true); emitState(); return null;
      case "login": case "start_auth":
        Object.assign(playback, { auth_state: "ready", username: "eduard" });
        emit("session", { auth_state: "ready", username: "eduard", error: "" }); emitState(); return null;
      case "logout": case "sign_out":
        parkPlaylistRun();
        detourContext = "";
        playlistInstall = null;
        Object.assign(playback, { auth_state: "logged_out", username: "", playing: false });
        emit("session", { auth_state: "logged_out", username: "", error: "" }); emitState(); return null;
      case "browse_followed_artists": return clone(followedArtists);
      case "browse_track_credits": return clone(trackCreditsPayload(args.id ?? args.trackId ?? "t0"));
      case "browse_track_lyrics": return clone(trackLyricsPayload(args.id ?? args.trackId ?? "t0"));
      case "get_cache_stats": return { entries: 0, bytes: 0 };
      default: return null;
    }
  },
};

/* `?presentation`: mimics shell presentation mode. */
const presenting = new URLSearchParams(location.search).has("presentation");
const PRESENTED_NAME = "Alex Rivera";
function presentationAnswer(cmd) {
  const library = [
    { ...fixtures.playlists[3], uri: "spotify:playlist:p4" },
    { ...fixtures.playlists[0], uri: "spotify:playlist:p1", owner: PRESENTED_NAME },
    { id: "al0", uri: "spotify:album:al0", name: "Album 0", owner: "Artist 1", tracks_total: 8 },
  ];
  switch (cmd) {
    case "get_presentation": return PRESENTED_NAME;
    case "get_state":
      return {
        playback: snapshot(), playlists: library,
        playlist_tree: library.map(({ id }) => ({ kind: "playlist", id })),
        settings: { ...clone(settings), spotify_listening_enabled: false, devices_enabled: false },
        library_fresh: true, me_id: "eduard",
      };
    case "browse_followed_artists": return [{ id: "ar1", uri: "spotify:artist:ar1", name: "Artist 1", cover_url: "" }];
    case "browse_saved_shows": return [];
    case "personal_api_status": return { client_id: "", connected: false, account_id: null, devices_authorized: false, authorization_pending: false, error: null };
    case "soloist_status": return { supported: true, enabled: false, installed: false, version: "", has_api_key: false, state: "off", logged_in: false, is_active: false, device_name: "Spotifine", error: "" };
    case "set_playback_backend":
    case "soloist_set_api_key":
    case "soloist_clear_api_key":
    case "soloist_install_or_update":
    case "soloist_reset_session":
      throw new Error("Playback engine settings are disabled in presentation mode.");
    default: return undefined;
  }
}

let realMode = null;
window.__TAURI_INTERNALS__ = {
  callbacks, transformCallback, runCallback, unregisterCallback,
  convertFileSrc: (source) => new URL(source, location.origin).href,
  metadata: { currentWindow: { label: "main" }, currentWebview: { windowLabel: "main", label: "main" } },
  invoke: async (cmd, args = {}) => {
    calls.push({ cmd, args: cmd === "soloist_set_api_key" ? { ...args, key: "[redacted]" } : args });
    const presented = presenting ? presentationAnswer(cmd) : undefined;
    if (presented !== undefined) return presented;
    return realMode ? realMode.invoke(cmd, args) : mock.invoke(cmd, args);
  },
};
window.__TAURI_EVENT_PLUGIN_INTERNALS__ = {
  unregisterListener: (event, eventId, handlerId) => unregisterListener(event, eventId, handlerId),
};
window.__harness = {
  calls, fixtures, callbacks, listeners, transformCallback, runCallback, unregisterCallback,
  listen: (event, handler, once = false) => {
    const handlerId = transformCallback(handler, once);
    const eventId = registerListener(event, handlerId);
    return Promise.resolve(() => unregisterListener(event, eventId, handlerId));
  },
  unlisten: unregisterListener, emit,
  invoke: (cmd, args) => window.__TAURI_INTERNALS__.invoke(cmd, args),
  getState: snapshot,
};

const simulateMac = new URLSearchParams(location.search).has("mac");
if (simulateMac) {
  Object.defineProperty(navigator, "userAgent", {
    value: "Mozilla/5.0 (Macintosh; Intel Mac OS X 14_0) AppleWebKit/605.1.15", configurable: true,
  });
  document.documentElement.dataset.os = "mac";
}

await import("../src/styles/app.css");
if (simulateMac) {
  const style = document.createElement("style");
  style.textContent = `:root[data-os="mac"] {
    --font-display: "Helvetica Neue", Arial, sans-serif;
    --font-text: "Helvetica Neue", Arial, sans-serif;
    --font-small: "Helvetica Neue", Arial, sans-serif;
  }`;
  document.head.appendChild(style);
}
const { mount } = await import("svelte");
const { default: App } = await import("../src/App.svelte");
const state = await import("../src/lib/state.svelte.js");
Object.assign(window.__harness, {
  navigate: (name, id = null, param = null) => state.navigate(name, id, param),
  back: () => state.goBack(),
  forward: () => state.goForward(),
  navigateArtist: (id, name = "") => state.navigateArtist(id, name),
});

if (new URLSearchParams(location.search).has("real")) {
  const { createRealMode } = await import("./ui-harness-real.js");
  realMode = await createRealMode({
    playback, settings, mock, state, emit, emitState, setCurrent, clone,
    redrawShuffleBag, playPlaylistRow, spliceIntoShuffleBag, upcomingIndices,
    installQueue,
    shuffleBag: { get: () => shuffleBag, set: (indices) => { shuffleBag = indices; } },
    snapshot,
  });
  if (realMode) window.__harness.real = realMode.helpers;
}

state.libraryState.loaded = true;
state.session.auth_state = "ready";
state.session.username = playback.username;
state.setLibrary(realMode ? realMode.library : fixtures.playlists, { tree: realMode ? realMode.tree : fixtures.playlistTree });
state.libraryState.fresh = true;

mount(App, { target: document.getElementById("app") });
if (realMode) realMode.openScene();
else if (presenting) state.navigate("library");
else state.navigate("playlist", "p1");
document.body.dataset.harnessReady = "true";
console.info("[harness] ready — commands log at window.__calls");
