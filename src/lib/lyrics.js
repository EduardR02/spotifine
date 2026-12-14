import { compiledToSource, sortCuts, sourceToCompiled } from "../components/track-edit.js";

const INTERLUDE_PATTERN = /^[\s♪♫♬♩.…•·-]+$/u;

export function isInterludeText(words) {
  const trimmed = typeof words === "string" ? words.trim() : "";
  return trimmed.length === 0 || INTERLUDE_PATTERN.test(trimmed);
}

/** Extract canonical sorted, non-overlapping cuts within [0, originalDuration]. */
export function normalizeEditCuts(edit, originalDuration) {
  const duration = Math.max(0, Number(originalDuration) || 0);
  if (!edit?.cuts?.length || duration <= 0) return [];
  const valid = sortCuts(
    edit.cuts
      .map((range) => ({ start_ms: Number(range?.start_ms), end_ms: Number(range?.end_ms) }))
      .filter((range) =>
        Number.isFinite(range.start_ms) && Number.isFinite(range.end_ms)
        && range.start_ms >= 0 && range.end_ms > range.start_ms && range.end_ms <= duration,
      ),
  );
  const merged = [];
  for (const range of valid) {
    const prev = merged[merged.length - 1];
    if (!prev || range.start_ms >= prev.end_ms) merged.push(range);
  }
  return merged;
}

/** Map current compiled playback position (ms) to source track coordinates (ms). */
export function playbackToLyricMs(compiledPosMs, edit = null, originalDurationMs = 0, wireDurationMs = 0) {
  const pos = Math.max(0, Math.round(Number(compiledPosMs) || 0));
  const cuts = normalizeEditCuts(edit, originalDurationMs);
  if (!cuts.length) return pos;
  return compiledToSource(pos, cuts, Math.round(Number(originalDurationMs) || 0), Math.round(Number(wireDurationMs) || 0));
}

/** Map a source lyric timestamp (ms) to compiled playback seek coordinates (ms). */
export function lyricToPlaybackMs(sourcePosMs, edit = null, originalDurationMs = 0, wireDurationMs = 0) {
  const pos = Math.max(0, Math.round(Number(sourcePosMs) || 0));
  const cuts = normalizeEditCuts(edit, originalDurationMs);
  if (!cuts.length) return pos;
  return sourceToCompiled(pos, cuts, Math.round(Number(originalDurationMs) || 0), Math.round(Number(wireDurationMs) || 0));
}

/**
 * Binary search over sorted lyric lines returning the index of the last line
 * with `start_time_ms <= sourcePosMs`, or `-1` before the first line.
 */
export function activeLyricIndex(lines, sourcePosMs) {
  if (!Array.isArray(lines) || lines.length === 0) return -1;
  const pos = Number(sourcePosMs);
  if (!Number.isFinite(pos) || pos < lines[0].start_time_ms) return -1;

  let lo = 0;
  let hi = lines.length - 1;
  while (lo < hi) {
    const mid = (lo + hi + 1) >>> 1;
    if (lines[mid].start_time_ms <= pos) lo = mid;
    else hi = mid - 1;
  }
  return lo;
}

/**
 * Compute exact wall-clock milliseconds until the next lyric line activates,
 * accounting for playback speed and optional Track Edit cuts.
 * Returns `null` when already on or past the final line.
 */
export function nextLyricDelayMs(
  lines,
  activeIndex,
  sourcePosMs,
  speed = 1,
  { edit = null, originalDurationMs = 0, wireDurationMs = 0, minDelayMs = 25 } = {},
) {
  if (!Array.isArray(lines) || lines.length === 0) return null;
  const nextIndex = activeIndex + 1;
  if (nextIndex < 0 || nextIndex >= lines.length) return null;

  const pos = Math.max(0, Number(sourcePosMs) || 0);
  const cuts = normalizeEditCuts(edit, originalDurationMs);

  let deltaMediaMs;
  if (cuts.length > 0) {
    const duration = Math.round(Number(originalDurationMs) || 0);
    const wire = Math.round(Number(wireDurationMs) || 0);
    const currentCompiled = sourceToCompiled(pos, cuts, duration, wire);
    // Find the first upcoming line whose compiled timestamp strictly exceeds the current position,
    // avoiding tight timer spins on lines clamped at the end of a cut/compiled timeline.
    deltaMediaMs = null;
    for (let i = nextIndex; i < lines.length; i++) {
      const candidateCompiled = sourceToCompiled(lines[i].start_time_ms, cuts, duration, wire);
      if (candidateCompiled > currentCompiled) {
        deltaMediaMs = candidateCompiled - currentCompiled;
        break;
      }
    }
    if (deltaMediaMs === null) return null;
  } else {
    const nextStartMs = lines[nextIndex].start_time_ms;
    deltaMediaMs = Math.max(0, nextStartMs - pos);
  }

  const playbackSpeed = Number.isFinite(speed) && speed > 0 ? speed : 1;
  return Math.max(minDelayMs, Math.ceil(deltaMediaMs / playbackSpeed));
}
