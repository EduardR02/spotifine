/* Stable row keys (`uri|id + added_at + context + occurrence`) for keyed lists, focus, and drags. */
const SEPARATOR = "\u0000";

export function occurrenceKeys(rows) {
  const counts = new Map();
  return rows.map((row) => {
    const identity = `${row.uri ?? row.id}${SEPARATOR}${row.added_at ?? ""}${SEPARATOR}${row.context ?? ""}`;
    const occurrence = counts.get(identity) ?? 0;
    counts.set(identity, occurrence + 1);
    return `${identity}${SEPARATOR}${occurrence}`;
  });
}

export function occurrenceIdentity(key) {
  return key.slice(0, key.lastIndexOf(SEPARATOR));
}

/** Project the native (URI, added_at) ranks onto the visible queue order. */
export function playlistOccurrenceRanks(rows, canonicalKeys, projectedKeys) {
  const counts = new Map(), ranks = new Map();
  for (let i = 0; i < rows.length; i++) {
    const row = rows[i];
    const identity = `${row.uri ?? ""}${SEPARATOR}${row.added_at ?? ""}`;
    const rank = counts.get(identity) ?? 0;
    counts.set(identity, rank + 1);
    ranks.set(canonicalKeys[i], rank);
  }
  return projectedKeys.map((key) => ranks.get(key));
}

/** Lazy index of key positions and identity multiplicities. */
export function occurrences(keys) {
  let indices = null;
  let counts = null;
  const build = () => {
    indices = new Map();
    counts = new Map();
    for (let i = 0; i < keys.length; i++) {
      indices.set(keys[i], i);
      const identity = occurrenceIdentity(keys[i]);
      counts.set(identity, (counts.get(identity) ?? 0) + 1);
    }
  };
  return {
    keys,
    indexOf(key) {
      if (!indices) build();
      return indices.get(key) ?? -1;
    },
    multiplicity(key) {
      if (!counts) build();
      return counts.get(occurrenceIdentity(key)) ?? 0;
    },
  };
}
