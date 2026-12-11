import { occurrenceIdentity, occurrenceKeys, occurrences } from "./occurrence-keys.js";

export function movePlaylistItem(list, from, to) {
  const [item] = list.splice(from, 1);
  list.splice(to, 0, item);
}

// Acknowledged moves have already left the queue. Reversing the remaining
// moves recovers their exact rows and occurrence tokens without keeping a copy
// of the full order for every in-flight edit.
export function rollbackPlaylistMoves(rows, tokens, pending) {
  rows = rows.slice();
  tokens = tokens.slice();
  for (let i = pending.length - 1; i >= 0; i--) {
    const { from, to } = pending[i];
    movePlaylistItem(rows, to, from);
    movePlaylistItem(tokens, to, from);
  }
  return { rows, tokens };
}

export function rebasePlaylistMoves(rows, confirmedTokens, queued) {
  const freshTokens = occurrenceKeys(rows);
  const sameOrder = freshTokens.length === confirmedTokens.length
    && freshTokens.every((token, i) => occurrenceIdentity(token) === occurrenceIdentity(confirmedTokens[i]));
  let tokens = sameOrder ? confirmedTokens : freshTokens;
  const origin = sameOrder ? null : { rows, tokens: freshTokens };
  const pending = [];
  let dropped = false;
  const before = !sameOrder && occurrences(confirmedTokens);
  const after = !sameOrder && occurrences(freshTokens);
  const unique = (token) => before.multiplicity(token) === 1 && after.multiplicity(token) === 1;
  for (const job of queued) {
    // If the server order changed, ordinal keys cannot tell which identical
    // occurrence moved. Do not silently substitute another copy of a song.
    if (!sameOrder && (!unique(job.token) || !unique(job.neighbor))) {
      dropped = true;
      continue;
    }
    const from = tokens.indexOf(job.token);
    const neighbor = tokens.indexOf(job.neighbor);
    const insertBefore = neighbor > from ? neighbor - 1 : neighbor;
    const to = job.after ? insertBefore + 1 : insertBefore;
    if (from === to) continue;
    if (!pending.length) {
      rows = rows.slice();
      tokens = tokens.slice();
    }
    movePlaylistItem(rows, from, to);
    movePlaylistItem(tokens, from, to);
    pending.push({ ...job, from, to });
  }
  return { rows, tokens, origin, pending, dropped };
}
