import { formatTime } from "../lib/time.js";

export const sortCuts = (list) =>
  list.sort((a, b) => a.start_ms - b.start_ms || a.end_ms - b.end_ms);

export function canonicalCuts(value = []) {
  return sortCuts(
    value.map(({ start_ms, end_ms }) => ({
      start_ms: Math.round(start_ms),
      end_ms: Math.round(end_ms),
    })),
  );
}

export function canonicalLoop(value) {
  if (!value) return null;
  return {
    start_ms: Math.round(value.start_ms),
    end_ms: Math.round(value.end_ms),
    play_count: value.play_count === undefined ? undefined : Number(value.play_count),
  };
}

export function editSnapshot(cuts = [], loopRange = null) {
  return JSON.stringify({ cuts: canonicalCuts(cuts), loop_range: canonicalLoop(loopRange) });
}

export function editSignature(edit) {
  return editSnapshot(edit?.cuts ?? [], edit?.loopRange ?? edit?.loop_range ?? null);
}

export function copyEdit(cuts = [], loopRange = null) {
  return {
    cuts: cuts.map((range) => ({ ...range })),
    loopRange: loopRange ? { ...loopRange } : null,
  };
}

export function editKey(edit) {
  return JSON.stringify({
    cuts: (edit?.cuts ?? []).map(({ start_ms, end_ms }) => [start_ms, end_ms]),
    loop: edit?.loopRange
      ? [edit.loopRange.start_ms, edit.loopRange.end_ms, edit.loopRange.play_count ?? null]
      : null,
  });
}

function numberMs(value) {
  const ms = Number(value);
  return Number.isFinite(ms) ? Math.max(0, ms) : 0;
}

/** Map a source timeline position (ms) to compiled one-pass playback position (ms). */
export function sourceToCompiled(position, cuts, duration, maxCompiled = 0) {
  const source = Math.max(0, Math.min(duration, Math.round(Number(position) || 0)));
  let removed = 0;
  for (const cut of cuts) {
    if (source <= cut.start_ms) break;
    if (source < cut.end_ms) return Math.max(0, cut.start_ms - removed);
    removed += cut.end_ms - cut.start_ms;
  }
  const compiled = Math.max(0, source - removed);
  return maxCompiled > 0 ? Math.min(compiled, maxCompiled) : compiled;
}

/** Map a compiled one-pass playback position (ms) back to original source coordinates (ms). */
export function compiledToSource(position, cuts, duration, wireDuration = 0) {
  const transportDuration = wireDuration > 0
    ? wireDuration
    : Math.max(0, duration - cuts.reduce((total, cut) => total + (cut.end_ms - cut.start_ms), 0));
  const compiled = Math.max(0, Math.min(transportDuration, Math.round(Number(position) || 0)));
  let removed = 0;
  for (const cut of cuts) {
    const seam = cut.start_ms - removed;
    if (compiled < seam) break;
    removed += cut.end_ms - cut.start_ms;
  }
  return Math.min(duration, compiled + removed);
}

/**
 * Compile source-coordinate edit cuts and loop range onto the player rail's
 * one-pass timeline, producing seam positions, loop span, and tooltip titles.
 */
export function makeEditTimeline(edit, originalValue, wireValue) {
  const originalDuration = numberMs(originalValue);
  const cuts = sortCuts(
    (edit?.cuts ?? [])
      .map((r) => ({ start_ms: Number(r?.start_ms), end_ms: Number(r?.end_ms) }))
      .filter((r) =>
        Number.isFinite(r.start_ms) && Number.isFinite(r.end_ms)
        && r.start_ms >= 0 && r.end_ms > r.start_ms && r.end_ms <= originalDuration,
      ),
  ).reduce((valid, r) => {
    const prev = valid[valid.length - 1];
    if (!prev || r.start_ms >= prev.end_ms) valid.push(r);
    return valid;
  }, []);

  const removedDuration = cuts.reduce((total, cut) => total + cut.end_ms - cut.start_ms, 0);
  const onePassDuration = Math.max(0, originalDuration - removedDuration);
  const wireDuration = numberMs(wireValue);
  const compiledDuration = edit && wireDuration > 0 ? wireDuration : onePassDuration;

  const toCompiled = (ms) => sourceToCompiled(ms, cuts, originalDuration);
  const percent = (value) => (compiledDuration > 0 ? Math.min(100, Math.max(0, (value / compiledDuration) * 100)) : 0);

  const seamByPosition = new Map();
  for (const cut of cuts) {
    const position = toCompiled(cut.start_ms);
    const existing = seamByPosition.get(position);
    const sourceText = `${formatTime(cut.start_ms)}–${formatTime(cut.end_ms)}`;
    if (existing) existing.sourceText += `, ${sourceText}`;
    else seamByPosition.set(position, { position, percent: percent(position), sourceText });
  }
  const seams = [...seamByPosition.values()].map((seam) => ({
    ...seam,
    title: `Cut seam at compiled ${formatTime(seam.position)}; removed source range ${seam.sourceText}.`,
  }));

  const rawLoop = edit?.loop_range;
  const loopStart = Number(rawLoop?.start_ms);
  const loopEnd = Number(rawLoop?.end_ms);
  const loopValid =
    Number.isFinite(loopStart) && Number.isFinite(loopEnd)
    && loopStart >= 0 && loopEnd > loopStart && loopEnd <= originalDuration
    && cuts.every((cut) => cut.end_ms <= loopStart || loopEnd <= cut.start_ms);

  const loop = loopValid ? (() => {
    const start = toCompiled(loopStart);
    const end = toCompiled(loopEnd);
    const startPercent = percent(start);
    const endPercent = percent(end);
    return {
      start, end, sourceStart: loopStart, sourceEnd: loopEnd,
      startPercent, endPercent, widthPercent: Math.max(0, endPercent - startPercent),
      title: `Loop span mapped to compiled ${formatTime(start)}–${formatTime(end)}; source ${formatTime(loopStart)}–${formatTime(loopEnd)}.`,
    };
  })() : null;

  const durationTitle = `Edited playback · compiled one-pass duration ${formatTime(compiledDuration)}; original duration ${formatTime(originalDuration)}.`;
  const markerTitle = [
    durationTitle,
    seams.length
      ? `Cut seams at compiled ${seams.map((s) => `${formatTime(s.position)} (source ${s.sourceText})`).join(", ")}.`
      : "",
    loop?.title ?? "",
  ].filter(Boolean).join(" ");

  return { originalDuration, onePassDuration, compiledDuration, seams, loop, markerTitle };
}
