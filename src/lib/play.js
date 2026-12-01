import { api, promotePlaylist } from "./state.svelte.js";

/** Play a record directly from a grid card (browse then queue). */
export async function playAlbumById(id) {
  const album = await api.browseAlbum(id);
  const tracks = album?.tracks ?? [];
  if (!tracks.length) throw new Error("No playable tracks were returned for this release.");
  await api.playQueue(tracks, 0, `album:${id}`, { automaticStart: true });
}

export async function playLikedSongs() {
  const page = await api.browseLikedSongs(null);
  const tracks = page?.tracks ?? [];
  if (!tracks.length) throw new Error("No liked songs came back.");
  await api.playQueue(tracks, 0, "liked", { automaticStart: true });
}

export async function playPlaylistById(id) {
  const playlist = await api.browsePlaylist(id);
  const tracks = playlist?.tracks ?? [];
  if (!tracks.length) throw new Error("This playlist has no playable songs.");
  await api.playQueue(tracks, 0, `playlist:${id}`, { automaticStart: true });
  promotePlaylist(id, { played: true });
  api.touchPlaylist(id).catch(() => {});
}

/** Shared single-flight busy guard for grid card play buttons. */
export async function cardPlay(busy, id, load, failure, stillCurrent = null) {
  if (busy.id) return "";
  busy.id = id;
  try {
    await load();
    return "";
  } catch (reason) {
    if (stillCurrent && !stillCurrent()) return "";
    return String(reason || failure);
  } finally {
    busy.id = "";
  }
}
