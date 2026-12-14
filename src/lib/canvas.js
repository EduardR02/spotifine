/* =====================================================================
   CANVAS — Now Playing loop ownership & gapless preload warming
   ===================================================================== */

import { createLruCache } from "./cache.js";

export const LOOKUP_WAIT_MS = 600;
export const FRAME_WAIT_MS = 1500;

/** Session-scoped Canvas URL lookups by track ID ("" = no Canvas; failures uncached). */
export function createCanvasLookups(load, max = 256) {
  const cache = createLruCache({ max });
  return {
    peek: (id) => cache.peek(id),
    lookup: (id) => cache.load(id, () => Promise.resolve(load(id)).then((canvas) => canvas?.url || "")),
    forget: () => cache.clear(),
  };
}

const realClock = {
  now: () => performance.now(),
  wait: (fn, ms) => setTimeout(fn, ms),
  unwait: (id) => clearTimeout(id),
};

function sameCover(a, b) {
  return a === b || (Boolean(a) && Boolean(b) && typeof a === "object" && typeof b === "object"
    && a.src === b.src && a.id === b.id && a.name === b.name);
}

/**
 * Owns the panel's Canvas/cover state for the playing record and gapless preload.
 * Holds the previous picture and ambient haze across a bounded Canvas decision so
 * each track change transitions once: straight to the Canvas or straight to the cover.
 */
export function createCanvasOwner({ lookups, decoded, changed, clock = realClock }) {
  let disposed = false;
  let key = "";
  let cover = null;
  let allowed = false;
  let visible = false;
  let canLookup = true;
  let generation = 0;
  let started = false;
  let since = 0;
  let timer = 0;
  let url = "";
  let ready = false;
  let haze = "cover";
  let preferCover = false;
  let shown = { loop: "", cover: null, swap: false };
  let ahead = "";
  let aheadTicket = 0;
  let warm = "";

  function settle() {
    if (!visible || haze === "hold") return;
    const swap = Boolean(url && ready);
    const loop = swap && !preferCover ? url : "";
    if (loop !== shown.loop || !sameCover(cover, shown.cover) || swap !== shown.swap) {
      shown = { loop, cover, swap };
    }
  }
  function publish() {
    if (disposed) return;
    settle();
    changed({ url, ready, haze, warm, shown });
  }
  function stop() {
    if (timer) clock.unwait(timer);
    timer = 0;
  }
  function light(source) {
    if (haze !== "hold") return;
    stop();
    haze = source;
  }
  function until(ms) {
    stop();
    const ticket = generation;
    timer = clock.wait(() => {
      timer = 0;
      if (ticket !== generation || haze !== "hold") return;
      haze = "cover";
      publish();
    }, Math.max(0, ms));
  }
  function none() {
    url = "";
    ready = false;
    preferCover = false;
    light("cover");
  }
  function found(source) {
    url = source;
    ready = decoded(source);
    if (ready) light("video");
    else if (haze === "hold") until(since + FRAME_WAIT_MS - clock.now());
  }
  function begin() {
    generation++;
    stop();
    started = false;
    url = "";
    ready = false;
    preferCover = false;
    haze = allowed && key ? "hold" : "cover";
  }
  function start() {
    started = true;
    since = clock.now();
    const known = lookups.peek(key);
    if (known !== undefined) return known ? found(known) : none();
    until(LOOKUP_WAIT_MS);
    const ticket = generation;
    const answer = (source) => {
      if (disposed || ticket !== generation) return;
      if (source) found(source);
      else none();
      publish();
    };
    lookups.lookup(key).then(answer, () => answer(""));
  }
  function prepare(next) {
    const wanted = allowed && visible && canLookup && next !== key ? next : "";
    if (wanted === ahead) return;
    ahead = wanted;
    const ticket = ++aheadTicket;
    const known = wanted ? lookups.peek(wanted) : "";
    warm = known ?? "";
    if (known !== undefined) return;
    lookups.lookup(wanted).then((answer) => {
      if (disposed || ticket !== aheadTicket || answer === warm) return;
      warm = answer;
      publish();
    }, () => {});
  }

  function update({ key: nextKey, cover: nextCover = null, enabled, visible: seen, ahead: next = "", ready: lookupReady = true }) {
    if (disposed) return;
    const wasVisible = visible;
    if (!sameCover(cover, nextCover)) cover = nextCover;
    if (nextKey !== key || enabled !== allowed) {
      key = nextKey;
      allowed = enabled;
      begin();
    }
    visible = seen;
    canLookup = Boolean(lookupReady);
    if (!visible && started && !ready) {
      generation++;
      stop();
      started = false;
      url = "";
      haze = allowed && key ? "hold" : "cover";
    }
    if (visible && !wasVisible) {
      if (started && url && ready && !decoded(url)) {
        // Video elements are unloaded while hidden (e.g. toggling Lyrics or closing the panel);
        // show cover art and hold haze briefly until the remounted video decodes its first frame.
        ready = false;
        shown = { loop: "", cover, swap: false };
        haze = "hold";
        since = clock.now();
        until(FRAME_WAIT_MS);
      } else if (haze === "hold" && (shown.loop || (shown.cover !== null && !sameCover(cover, shown.cover)))) {
        // Track changed while hidden: never remount the previous track's Canvas loop.
        shown = { loop: "", cover, swap: false };
      }
    }
    if (visible && allowed && key && !started) {
      if (canLookup) {
        start();
      } else if (haze === "hold" && !timer) {
        since = clock.now();
        until(LOOKUP_WAIT_MS);
      }
    }
    prepare(next);
    publish();
  }
  function arrive(source) {
    if (disposed || !visible || !source || source !== url || ready) return;
    ready = true;
    light("video");
    publish();
  }
  function fail(source) {
    if (disposed || !source) return;
    if (source === warm) warm = "";
    if (source === url) none();
    if (haze === "hold" && source === shown.loop) shown = { ...shown, loop: "", swap: false };
    publish();
  }
  function swap() {
    if (disposed || haze === "hold" || !(url && ready)) return;
    preferCover = !preferCover;
    publish();
  }
  function dispose() {
    disposed = true;
    generation++;
    aheadTicket++;
    stop();
  }
  return { update, arrive, fail, swap, dispose };
}
