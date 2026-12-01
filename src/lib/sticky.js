/** IntersectionObserver tracker publishing stuck sub-header height for the unified top blur band. */
const stuckBars = new Map();
const listeners = new Set();
let publishedHeight = 0;

function publishStuckHeight() {
  let max = 0;
  for (const height of stuckBars.values()) if (height > max) max = height;
  if (max === publishedHeight) return;
  publishedHeight = max;
  for (const fn of listeners) fn(max);
}

export function watchStuckHeight(fn) {
  listeners.add(fn);
  fn(publishedHeight);
  return () => listeners.delete(fn);
}

export function observeStuck(sentinel, onChange, barEl = sentinel?.nextElementSibling ?? null) {
  const scroller = sentinel?.closest(".scroll");
  if (!scroller) return undefined;
  const topbar = parseFloat(getComputedStyle(document.documentElement).getPropertyValue("--topbar-h")) || 52;
  const id = Symbol("stuck");
  let stuck = false;
  let resize = null;

  const reportHeight = () => {
    const height = Math.round(barEl?.getBoundingClientRect().height || barEl?.offsetHeight || 0);
    stuckBars.set(id, height);
    publishStuckHeight();
  };
  const stopResize = () => { resize?.disconnect(); resize = null; };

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
  }, { root: scroller, rootMargin: `-${topbar + 1}px 0px 0px 0px` });
  observer.observe(sentinel);
  return () => {
    observer.disconnect();
    stopResize();
    if (stuckBars.delete(id)) publishStuckHeight();
  };
}
