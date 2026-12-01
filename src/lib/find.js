/* In-page track filtering: case/accent-folded substring matching with per-track WeakMap cache. */

export function fold(text) {
  return String(text ?? "").normalize("NFD").replace(/\p{M}+/gu, "").toLocaleLowerCase();
}

export function findTerms(query) {
  return fold(query).split(/\s+/).filter(Boolean);
}

const haystacks = new WeakMap();

function haystack(track) {
  let text = haystacks.get(track);
  if (text === undefined) {
    text = fold(`${track.name ?? ""}\n${(track.artist_names ?? []).join("\n")}`);
    haystacks.set(track, text);
  }
  return text;
}

export function findTracks(tracks, terms) {
  const rows = [], at = [];
  for (let i = 0; i < tracks.length; i++) {
    const text = haystack(tracks[i]);
    if (terms.every((term) => text.includes(term))) {
      rows.push(tracks[i]);
      at.push(i);
    }
  }
  return { rows, at };
}
