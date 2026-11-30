/**
 * "Is this sticky bar currently covering content?"
 *
 * TrackList, QueueView, HistoryView and DiscographyView all stick a sub-header
 * directly beneath `.topbar`. When stuck, their shared height is published here
 * so `.scroll-top-band` (TopBar.svelte) extends behind them in ONE unified
 * backdrop-filter pass instead of stacking separate blurred strips and occluded
 * melt bands.
 *
 * The mechanism is deliberate and is the only one allowed here. Not
 * `animation-timeline: scroll()` and not a per-frame scroll listener: an
 * IntersectionObserver on a zero-size sentinel parked where the bar begins to
 * stick fires twice — once going down, once coming back — and costs nothing in
 * between.
 */

const stuckBars = new Map();
const listeners = new Set();
let publishedHeight = 0;

function publishStuckHeight() {
  let max = 0;
  for (const height of stuckBars.values()) {
    if (height > max) max = height;
  }
  if (max === publishedHeight) return;
  publishedHeight = max;
  for (const fn of listeners) fn(max);
}

/** Subscribe to the current stuck sub-header height (0 when none is stuck). */
export function watchStuckHeight(fn) {
  listeners.add(fn);
  fn(publishedHeight);
  return () => listeners.delete(fn);
}

/**
 * @param sentinel  a zero-height element immediately before the sticky bar
 * @param onChange  called with `true` while the bar is stuck
 * @param barEl     optional sticky bar element whose height is published while stuck
 * @returns cleanup, or undefined when there is no scroll ancestor
 */
export function observeStuck(sentinel, onChange, barEl = sentinel?.nextElementSibling ?? null) {
  const scroller = sentinel?.closest(".scroll");
  if (!scroller) return undefined;
  /* Read the offset from the token rather than copying the number, once, at
     setup — the bar sticks under the topbar and both must agree. */
  const topbar =
    parseFloat(getComputedStyle(document.documentElement).getPropertyValue("--topbar-h")) || 52;
  const id = Symbol("stuck");
  let stuck = false;
  let resize = null;

  const reportHeight = () => {
    const height = Math.round(barEl?.getBoundingClientRect().height || barEl?.offsetHeight || 0);
    stuckBars.set(id, height);
    publishStuckHeight();
  };

  const stopResize = () => {
    resize?.disconnect();
    resize = null;
  };

  const observer = new IntersectionObserver(([entry]) => {
    const next = !entry.isIntersecting;
    if (next === stuck) return;
    stuck = next;
    onChange(next);
    if (next) {
      reportHeight();
      if (barEl && typeof ResizeObserver === "function") {
        resize = new ResizeObserver(reportHeight);
        resize.observe(barEl);
      }
    } else {
      stopResize();
      if (stuckBars.delete(id)) publishStuckHeight();
    }
  }, {
    root: scroller,
    rootMargin: `-${topbar + 1}px 0px 0px 0px`,
  });
  observer.observe(sentinel);
  return () => {
    observer.disconnect();
    stopResize();
    if (stuckBars.delete(id)) publishStuckHeight();
  };
}
