import { formatExactTime, formatTime, parseExactTime } from "./time.js";

const normalize = (value) => String(value ?? "").normalize("NFKC").toLowerCase();

/** Extract deduplicated artist/album filter choices from playlist tracks (keyed by ID when present). */
export function cleanupChoices(tracks, field) {
  const choices = new Map();
  for (const track of tracks) {
    const names = field === "artist" ? track.artist_names ?? [] : [track.album_name];
    const ids = field === "artist" ? track.artist_ids ?? [] : [track.album_id];
    names.forEach((name, index) => {
      if (!name) return;
      const id = ids[index] || "";
      const normalized = normalize(name);
      const key = id ? `id:${id}` : `name:${normalized}`;
      const existing = choices.get(key);
      if (existing) existing.count += 1;
      else choices.set(key, {
        key, id, name, normalized, count: 1,
        hint: field === "artist" ? track.name : (track.artist_names ?? []).join(", "),
      });
    });
  }
  return [...choices.values()].sort((a, b) => a.name.localeCompare(b.name));
}

export function filterCleanupChoices(choices, query) {
  const text = normalize(query).trim();
  return choices.filter((choice) => choice.normalized.includes(text));
}

export function cleanupDuration(value) {
  const duration = parseExactTime(value);
  return duration !== null && duration > 0 && Number.isSafeInteger(duration) ? duration : null;
}

/** Parse `YYYY-MM-DD` as local midnight, rejecting nonexistent calendar dates. */
export function parseLocalDate(value) {
  const parts = /^(\d{4})-(\d{2})-(\d{2})$/.exec(String(value ?? "").trim());
  if (!parts) return null;
  const [year, month, day] = parts.slice(1).map(Number);
  const date = new Date(year, month - 1, day);
  return date.getMonth() === month - 1 && date.getDate() === day ? date.getTime() : null;
}

/** Local-calendar cutoff `amount` units before `now`, clamping short months down. */
export function addedCutoff(amount, unit, now = Date.now()) {
  const date = new Date(now);
  if (unit === "days" || unit === "weeks") {
    date.setDate(date.getDate() - amount * (unit === "weeks" ? 7 : 1));
    return date.getTime();
  }
  const day = date.getDate();
  date.setDate(1);
  date.setMonth(date.getMonth() - (unit === "years" ? amount * 12 : amount));
  const lastDay = new Date(date.getFullYear(), date.getMonth() + 1, 0).getDate();
  date.setDate(Math.min(day, lastDay));
  return date.getTime();
}

const DATE_LABEL = new Intl.DateTimeFormat(undefined, { year: "numeric", month: "short", day: "numeric" });
const SONG_VERBS = {
  contains: "contains",
  "not-contains": "doesn't contain",
  words: "has whole words",
  "not-words": "doesn't have whole words",
};
const UNIT_NAMES = { days: "day", weeks: "week", months: "month", years: "year" };

export function ruleLabel(rule) {
  if (rule.field === "artist" || rule.field === "album") {
    const noun = rule.field === "artist" ? "Artist" : "Album";
    return `${noun} ${rule.operator === "is-not" ? "is not" : "is"} ${rule.choice.name}`;
  }
  if (rule.field === "song") return `Song ${SONG_VERBS[rule.operator]} “${rule.text}”`;
  if (rule.field === "duration") {
    const time = rule.duration % 1000 ? formatExactTime(rule.duration) : formatTime(rule.duration);
    return `${rule.operator === "shorter" ? "Shorter" : "Longer"} than ${time}`;
  }
  if (rule.field === "added-before" || rule.field === "added-after") {
    return `Added ${rule.field === "added-before" ? "before" : "after"} ${DATE_LABEL.format(rule.date)}`;
  }
  if (rule.field === "older") {
    const unit = UNIT_NAMES[rule.unit];
    return `Older than ${rule.amount} ${unit}${rule.amount === 1 ? "" : "s"}`;
  }
  return "No longer playable";
}

const ADDED_FIELDS = new Set(["added-before", "added-after", "older"]);
const NEGATED = new Set(["is-not", "not-contains", "not-words"]);

function addedAt(track) {
  const value = Number(track.added_at);
  return Number.isFinite(value) && value > 0 ? value : null;
}

const FOLDED_TITLES = new WeakMap();
function foldedTitle(track) {
  let folded = FOLDED_TITLES.get(track);
  if (folded === undefined) {
    folded = normalize(track.name);
    FOLDED_TITLES.set(track, folded);
  }
  return folded;
}

function rulePredicate(rule, lenient) {
  if (rule.field === "artist" || rule.field === "album") {
    const wanted = rule.choice.normalized;
    return (track) => {
      const names = rule.field === "artist" ? track.artist_names ?? [] : [track.album_name];
      const ids = rule.field === "artist" ? track.artist_ids ?? [] : [track.album_id];
      return names.some((name, index) => rule.choice.id
        ? ids[index] === rule.choice.id
        : !ids[index] && normalize(name) === wanted);
    };
  }
  if (rule.field === "duration") {
    return (track) => Number.isFinite(track.duration_ms) && track.duration_ms > 0 && (
      rule.operator === "shorter" ? track.duration_ms < rule.duration : track.duration_ms > rule.duration
    );
  }
  if (rule.field === "song") {
    const text = normalize(rule.text);
    if (rule.operator !== "words" && rule.operator !== "not-words") {
      return (track) => foldedTitle(track).includes(text);
    }
    const escaped = text.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
    const words = new RegExp(`(?<![\\p{L}\\p{N}\\p{M}_])${escaped}(?![\\p{L}\\p{N}\\p{M}_])`, "u");
    return (track) => words.test(foldedTitle(track));
  }
  if (rule.field === "unavailable") return (track) => track.unavailable === true;
  if (rule.field === "older") {
    const cutoff = rule.before;
    return (track) => { const added = addedAt(track); return added === null ? lenient : added < cutoff; };
  }
  const cutoff = rule.date;
  const before = rule.field === "added-before";
  return (track) => {
    const added = addedAt(track);
    return added === null ? lenient : (before ? added < cutoff : added > cutoff);
  };
}

function ruleMatcher(rule, lenient = false) {
  const matches = rulePredicate(rule, lenient);
  return NEGATED.has(rule.operator) ? (track) => !matches(track) : matches;
}

const NO_CANDIDATES = new Map();
const NOTHING_KEPT = new Set();

/** Index the affected rows once per rule change. Removal and keep marks are by URI. */
export function cleanupMatches(tracks, rules, grouping) {
  if (!rules.length) return { rows: [], candidates: NO_CANDIDATES, extras: NO_CANDIDATES, extraCount: 0, missingCount: 0, undatedCount: 0 };
  const matches = grouping === "all"
    ? (matchers, track) => matchers.every((one) => one(track))
    : (matchers, track) => matchers.some((one) => one(track));
  const matchers = rules.map((rule) => ruleMatcher(rule));
  const lenient = rules.some((rule) => ADDED_FIELDS.has(rule.field))
    ? rules.map((rule) => ruleMatcher(rule, true))
    : null;
  const direct = new Uint8Array(tracks.length);
  const candidates = new Map();
  let missingCount = 0;
  let undatedCount = 0;
  tracks.forEach((track, index) => {
    if (!matches(matchers, track)) {
      if (lenient && matches(lenient, track)) undatedCount += 1;
    } else if (!track.uri) {
      missingCount += 1;
    } else {
      direct[index] = 1;
      candidates.set(track.uri, (candidates.get(track.uri) ?? 0) + 1);
    }
  });
  const rows = [];
  const extras = new Map();
  let extraCount = 0;
  if (candidates.size) tracks.forEach((track, index) => {
    const extra = !direct[index];
    if (extra) {
      if (!candidates.has(track.uri)) return;
      extras.set(track.uri, (extras.get(track.uri) ?? 0) + 1);
      extraCount += 1;
    }
    rows.push({ track, index, extra });
  });
  return { rows, candidates, extras, extraCount, missingCount, undatedCount };
}

/** Compute counts from keep marks without rebuilding rows or the removal payload. */
export function cleanupSelection(run, kept = NOTHING_KEPT) {
  let removalCount = run.rows.length;
  let extraCount = run.extraCount;
  let keptCount = 0;
  for (const uri of kept) {
    const direct = run.candidates.get(uri);
    if (!direct) continue;
    const extra = run.extras.get(uri) ?? 0;
    removalCount -= direct + extra;
    extraCount -= extra;
    keptCount += 1;
  }
  return {
    keptCount, removalCount, extraCount,
    duplicateCount: removalCount - (run.candidates.size - keptCount),
    missingCount: run.missingCount,
    undatedCount: run.undatedCount,
  };
}

export function cleanupRemovalUris(run, kept = NOTHING_KEPT) {
  const uris = [];
  for (const uri of run.candidates.keys()) if (!kept.has(uri)) uris.push(uri);
  return uris;
}
