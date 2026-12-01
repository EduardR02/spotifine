import { flushSync } from "svelte";

/** Responsive detail-header cover size based on content pane width (`ui.paneWidth`). */
export function detailArtSize(pane) {
  const width = pane || 1200;
  if (width >= 760) return 184;
  if (width >= 560) return 144;
  return 104;
}

export const PANE_MIN = 400;
export const PANEL_MIN = 272;
const CANVAS_ASPECT = 9 / 16;
const CANVAS_SHARP = 720 * 1.2;

/** Compute Now Playing panel width bounds capped by Canvas natural aspect and pane minimum. */
export function panelLayout({ width, height, start, gutter, dpr = 1, user = null }) {
  const natural = Math.min(height * CANVAS_ASPECT, CANVAS_SHARP / dpr);
  const min = Math.min(PANEL_MIN, natural);
  const room = width - start - gutter - PANE_MIN;
  const max = Math.max(min, Math.min(natural, room));
  const want = user ?? Math.min(natural, width / 3);
  return { fits: room >= min, width: snapPanel(Math.min(max, Math.max(min, want)), dpr), min, max };
}

/** Snap panel width down to whole device pixels so pane/panel seams stay crisp. */
export function snapPanel(width, dpr = 1) {
  return Math.floor(width * dpr + 1e-6) / dpr;
}

const reducedMotion =
  typeof window !== "undefined" && window.matchMedia
    ? window.matchMedia("(prefers-reduced-motion: reduce)")
    : null;

let morphs = 0;

/** Animate shell layout toggles via View Transitions without per-frame relayout. */
export function morphLayout(update) {
  const root = document.documentElement;
  if (!document.startViewTransition || reducedMotion?.matches || document.hidden) {
    update();
    return;
  }
  morphs += 1;
  root.classList.add("morphing");
  const transition = document.startViewTransition(() => {
    update();
    flushSync();
  });
  transition.ready.catch(() => {});
  transition.finished
    .catch(() => {})
    .finally(() => {
      morphs -= 1;
      if (!morphs) root.classList.remove("morphing");
    });
}
