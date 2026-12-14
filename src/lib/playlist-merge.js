/* Pure deduplication planner for merging one playlist's songs into another. */

const TRACK_URI_PREFIX = "spotify:track:";

function normalizeTrackUri(track) {
  const uri = typeof track?.uri === "string" ? track.uri.trim() : "";
  return uri.startsWith(TRACK_URI_PREFIX) && uri.length > TRACK_URI_PREFIX.length ? uri : null;
}

/**
 * Computes which track URIs from `sourceTracks` should be appended to `targetTracks`,
 * preserving source order and skipping unavailable/non-track items, tracks already in
 * `targetTracks`, and duplicate occurrences within `sourceTracks`.
 */
export function planPlaylistMerge(sourceTracks, targetTracks) {
  const targetUris = new Set();
  for (const track of targetTracks ?? []) {
    const uri = normalizeTrackUri(track);
    if (uri) targetUris.add(uri);
  }

  const seenInSource = new Set();
  const urisToAdd = [];
  let duplicateInTarget = 0;
  let duplicateInSource = 0;
  let skippedUnavailable = 0;

  for (const track of sourceTracks ?? []) {
    const uri = track?.unavailable ? null : normalizeTrackUri(track);
    if (!uri) {
      skippedUnavailable += 1;
      continue;
    }
    if (targetUris.has(uri)) {
      duplicateInTarget += 1;
      continue;
    }
    if (seenInSource.has(uri)) {
      duplicateInSource += 1;
      continue;
    }
    seenInSource.add(uri);
    urisToAdd.push(uri);
  }

  return {
    urisToAdd,
    duplicateInTarget,
    duplicateInSource,
    skippedUnavailable,
    sourceTotal: Array.isArray(sourceTracks) ? sourceTracks.length : 0,
  };
}
