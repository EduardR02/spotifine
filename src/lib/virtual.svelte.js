import { tick, untrack } from "svelte";

/** Compute clamped `[first, last)` visible row range inside a shared pane scroller. */
export function rowWindow(body, scroller, rowH, overscan, length) {
  const above = scroller.getBoundingClientRect().top - body.getBoundingClientRect().top;
  const first = Math.min(Math.max(0, Math.floor(above / rowH) - overscan), length);
  const last = Math.min(
    length,
    Math.max(first, Math.ceil((above + scroller.clientHeight) / rowH) + overscan),
  );
  return { first, last };
}

/** Merge `[first, last)` with any retained out-of-window indices, sorted and unique in `[0, length)`. */
export function collectIndices(first, last, length, extra = []) {
  const cappedLast = Math.min(last, length);
  if (!extra.length) {
    const out = [];
    for (let i = first; i < cappedLast; i++) out.push(i);
    return out;
  }
  const set = new Set();
  for (let i = first; i < cappedLast; i++) set.add(i);
  for (const idx of extra) {
    if (idx >= 0 && idx < length) set.add(idx);
  }
  return [...set].sort((a, b) => a - b);
}

/** Attach a passive rAF-coalesced scroll listener and ResizeObserver to a scroller (plus optional extra targets). */
export function watchScrollFrame(scroller, onFrame, extraTargets = [], onResize = null) {
  let frame = 0;
  const schedule = () => {
    if (frame) return;
    frame = requestAnimationFrame(() => {
      frame = 0;
      onFrame();
    });
  };
  scroller.addEventListener("scroll", schedule, { passive: true });
  const ro = new ResizeObserver(onResize ?? schedule);
  ro.observe(scroller);
  for (const el of extraTargets) {
    if (el && el !== scroller) ro.observe(el);
  }
  return {
    schedule,
    ro,
    destroy() {
      scroller.removeEventListener("scroll", schedule);
      ro.disconnect();
      if (frame) cancelAnimationFrame(frame);
      frame = 0;
    },
  };
}

/**
 * Shared virtual row-window engine with plain shadow bounds (so measure() never
 * subscribes callers), rAF scroll throttling, ResizeObserver, and optional
 * pre-patch source reset / length clamp.
 */
export function createRowWindow({
  body,
  scroller: getScroller,
  rowHeight,
  overscan = 6,
  length: getLength,
  enabled = () => true,
  observe = () => [],
  sourceKey = null,
  deps = null,
  deferMeasure = false,
  noScrollerShowsAll = false,
  onMeasure = null,
}) {
  let first = $state(0);
  let last = $state(0);
  // Plain mirrors keep measure() free of reactive reads.
  let curFirst = 0;
  let curLast = 0;
  let resetFrame = 0;

  const resolveScroller = (el) => (getScroller ? getScroller(el) : el?.closest(".scroll") ?? null);
  const resolveRowH = () => (typeof rowHeight === "function" ? rowHeight() : rowHeight);

  function setRange(f, l) {
    curFirst = f;
    curLast = l;
    first = f;
    last = l;
  }

  function measure(scrollerOverride = null) {
    const el = body();
    const scroller = scrollerOverride ?? resolveScroller(el);
    if (!el || !scroller) return;
    const len = getLength();
    const rowH = resolveRowH();
    if (!rowH) return;
    const { first: f, last: l } = rowWindow(el, scroller, rowH, overscan, len);
    const changed = f !== curFirst || l !== curLast;
    if (changed) setRange(f, l);
    onMeasure?.(scroller, f, l, changed);
  }

  function reset(scrollTopZero = false) {
    const el = body();
    const scroller = resolveScroller(el);
    const len = getLength();
    if (scrollTopZero) {
      setRange(0, 0);
      if (!scroller) return;
      scroller.scrollTop = 0;
      if (resetFrame) cancelAnimationFrame(resetFrame);
      resetFrame = requestAnimationFrame(() => {
        resetFrame = 0;
        measure(scroller);
      });
      return;
    }
    const rowH = resolveRowH();
    const initialLast = scroller && rowH
      ? Math.min(len, Math.ceil(scroller.clientHeight / rowH) + overscan)
      : len;
    setRange(0, initialLast);
  }

  function clamp(len) {
    const maxFirst = Math.max(0, len - 1);
    const f = Math.min(curFirst, maxFirst);
    const l = Math.min(Math.max(curLast, f), len);
    setRange(f, l);
  }

  if (sourceKey) {
    let seenSource = Symbol();
    let seenLength = -1;
    $effect.pre(() => {
      if (!enabled()) return;
      const len = getLength();
      const el = body();
      if (!el) return;
      const src = sourceKey();
      const sourceChanged = src !== seenSource;
      const lengthChanged = len !== seenLength;
      if (!sourceChanged && !lengthChanged) return;
      seenSource = src;
      seenLength = len;
      if (sourceChanged) reset(false);
      else clamp(len);
    });
  }

  // Re-measure on data/layout changes without tearing down listeners.
  $effect(() => {
    if (!enabled()) return;
    const len = getLength();
    deps?.();
    const el = body();
    if (!el) return;
    const scroller = resolveScroller(el);
    if (!scroller) {
      if (noScrollerShowsAll) setRange(0, len);
      return;
    }
    if (deferMeasure) {
      let active = true;
      tick().then(() => {
        if (active) measure();
      });
      return () => { active = false; };
    }
    untrack(() => measure(scroller));
  });

  // Wire scroll + ResizeObserver once per mounted container/scroller.
  $effect(() => {
    if (!enabled()) return;
    const el = body();
    if (!el) return;
    const extra = observe();
    const scroller = resolveScroller(el);
    if (!scroller) return;
    const handle = watchScrollFrame(scroller, () => measure(scroller), extra);
    untrack(() => measure(scroller));
    return () => {
      handle.destroy();
      if (resetFrame) cancelAnimationFrame(resetFrame);
      resetFrame = 0;
    };
  });

  return {
    get first() { return first; },
    get last() { return last; },
    get curFirst() { return curFirst; },
    get curLast() { return curLast; },
    measure,
    reset,
    clamp,
    setRange,
  };
}
