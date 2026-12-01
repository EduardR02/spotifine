/**
 * Projects the two playlist shelves from one artist overview. Dedupe order is
 * part of the UI contract: Artist Pick wins, then Artist playlists, then
 * Discovered on.
 */
export function artistPlaylistCollections(overview) {
  const seen = new Set();
  if (overview?.artist_pick?.id) seen.add(overview.artist_pick.id);

  function unique(items) {
    const result = [];
    for (const playlist of items ?? []) {
      if (!playlist?.id || seen.has(playlist.id)) continue;
      seen.add(playlist.id);
      result.push(playlist);
    }
    return result;
  }

  return {
    artist: unique(overview?.artist_playlists),
    discovered: unique(overview?.discovered_on),
  };
}

function meaningfulOwner(playlist) {
  const isGeneric = (owner) =>
    !owner ||
    /^(?:spotify(?:\b|[_-]).*|user(?:\b|[_-]).*|unknown|owner|me|you)$/i.test(owner);
  return [playlist?.owner, playlist?.owner_name, playlist?.owner_id]
    .map((value) => String(value ?? "").replace(/\s+/g, " ").trim())
    .find((owner) => !isGeneric(owner)) ?? "";
}

/** Shared plain-text subtitle for every playlist card surface. */
export function playlistSubtitle(playlist) {
  const description = String(playlist?.description ?? "").replace(/\s+/gu, " ").trim();
  if (description) return description;

  const owner = meaningfulOwner(playlist);
  if (owner) return `By ${owner}`;

  const count = [playlist?.tracks_total, playlist?.track_count]
    .map((value) => Number(value))
    .find((value) => Number.isFinite(value) && value > 0);
  if (count !== undefined) return `${Math.round(count)} songs`;
  return "Playlist";
}
