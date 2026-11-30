/* =====================================================================
   CANVAS — what the panel shows, and what lights the haze

   The panel (NowPlayingPanel.svelte) shows a record's Canvas when it has
   one, and the haze (Ambient.svelte) follows the active picture: the
   Canvas while it is shown, and the cover otherwise.

   Record changes never hold the previous picture or haze behind a network
   round-trip:
     - If the new record's Canvas is already decoded (warmed ahead during
       gapless preload or already held in the panel), it switches straight
       to that loop and lights the haze from it immediately.
     - Otherwise it switches immediately to the new record's cover and
       lights the haze from that cover, then crossfades both to the Canvas
       if and when its first frame decodes.

   A lookup is asked for the record playing, and for the one the engine is
   fetching ahead in the last seconds of a track (its gapless preload,
   `preload_uri`), never for anything else; every answer, "none" included,
   is kept for the session. The record fetched ahead also has its loop
   loaded (`warm`), so an automatic advance goes straight from one Canvas
   to the next and the haze is lit from the new one in the same moment.

   Every answer is taken only for the record it was asked for: a skip in
   the middle of a lookup or a warm-up leaves nothing behind.
   ===================================================================== */

/**
 * The Canvas lookups made this session, by track id: a URL, or "" for none.
 * Concurrent askers share one request; a failure is not kept, so a later
 * look asks again. `forget` drops everything, answers still in flight
 * included (the account changed, and with it the answers).
 */
export function createCanvasLookups(load, max = 256) {
  const known = new Map();
  const pending = new Map();
  let epoch = 0;
  return {
    /** The answer, or undefined when it has not been asked. */
    peek: (id) => known.get(id),
    lookup(id) {
      if (known.has(id)) return Promise.resolve(known.get(id));
      const inflight = pending.get(id);
      if (inflight) return inflight;
      const asked = epoch;
      let request;
      try {
        request = Promise.resolve(load(id));
      } catch (error) {
        request = Promise.reject(error);
      }
      const answer = request
        .then((canvas) => {
          const url = canvas?.url || "";
          if (asked === epoch) {
            known.set(id, url);
            if (known.size > max) known.delete(known.keys().next().value);
          }
          return url;
        })
        .finally(() => {
          if (pending.get(id) === answer) pending.delete(id);
        });
      pending.set(id, answer);
      return answer;
    },
    forget() {
      epoch++;
      known.clear();
      pending.clear();
    },
  };
}

/**
 * The panel's Canvas and picture, one record at a time.
 *
 * `decoded(url)` answers whether the panel already holds that loop with a
 * frame decoded (warmed ahead, shared with the last record, or held on
 * screen). `changed` receives { url, ready, haze, warm, shown } after every
 * update:
 *   url    the playing record's Canvas; "" while unknown, or for none
 *   ready  its first frame is decoded
 *   haze   "cover" | "video": what the haze is lit from
 *   warm   the loop to load ahead, for the record the engine fetches ahead
 *   shown  what the panel shows: { loop, cover, swap } — the loop on screen
 *          ("" for none), the cover under it (the `cover` its record was
 *          given), and whether that record offers the cover/Canvas choice.
 *          The same object until it changes.
 */
export function createCanvasOwner({ lookups, decoded, changed }) {
  let disposed = false;
  let key = "";
  let cover = null;
  let allowed = false;
  let visible = false;
  /** Bumped by every change of record; an answer for an older one is dropped. */
  let generation = 0;
  /** The record's lookup has begun. It waits for the window to be seen. */
  let started = false;
  let url = "";
  let ready = false;
  /** A look at this record's cover; the next record arrives on its Canvas. */
  let preferCover = false;
  let shown = { loop: "", cover: null, swap: false };
  let ahead = "";
  let aheadTicket = 0;
  let warm = "";

  function settle() {
    if (!visible) return;
    const swap = Boolean(url && ready);
    const loop = swap && !preferCover ? url : "";
    if (loop !== shown.loop || cover !== shown.cover || swap !== shown.swap) {
      shown = { loop, cover, swap };
    }
  }
  function publish() {
    if (disposed) return;
    settle();
    const haze = url && ready && !preferCover ? "video" : "cover";
    changed({ url, ready, haze, warm, shown });
  }
  function none() {
    url = "";
    ready = false;
    preferCover = false;
  }
  function found(source) {
    url = source;
    ready = decoded(source);
  }
  function begin() {
    generation++;
    started = false;
    url = "";
    ready = false;
    preferCover = false;
  }
  function start() {
    started = true;
    const known = lookups.peek(key);
    if (known !== undefined) return known ? found(known) : none();
    const ticket = generation;
    const answer = (source) => {
      if (disposed || ticket !== generation) return;
      if (source) found(source);
      else none();
      publish();
    };
    lookups.lookup(key).then(answer, () => answer(""));
  }
  /** The record fetched ahead, while Canvas is on and the window is seen. */
  function prepare(next) {
    const wanted = allowed && visible && next !== key ? next : "";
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

  /**
   * The record playing: its track id ("" for none, or for an episode) and
   * its cover (any value, handed back in `shown`); whether its Canvas may
   * be shown; whether the window is seen; and the record the engine is
   * fetching ahead ("" for none).
   */
  function update({ key: nextKey, cover: nextCover = null, enabled, visible: seen, ahead: next = "" }) {
    if (disposed) return;
    cover = nextCover;
    if (nextKey !== key || enabled !== allowed) {
      key = nextKey;
      allowed = enabled;
      begin();
    }
    visible = seen;
    /* Closing keeps the displayed picture, not a lookup/decode still running
       behind it. Its answer may fill the lookup cache, and is adopted when
       visible again. */
    if (!visible && started && !ready) {
      generation++;
      started = false;
      url = "";
    }
    if (allowed && key && !started && visible) start();
    prepare(next);
    publish();
  }
  /** A loop's first frame is decoded. */
  function arrive(source) {
    if (disposed || !visible || !source || source !== url || ready) return;
    ready = true;
    publish();
  }
  /** A loop could not be loaded. The record's own means the cover from now
      on; one warmed for nothing is not loaded again for this preload. */
  function fail(source) {
    if (disposed || !source) return;
    if (source === warm) warm = "";
    if (source === url) none();
    publish();
  }
  /** The cover/Canvas choice, for a record whose loop is on offer. */
  function swap() {
    if (disposed || !(url && ready)) return;
    preferCover = !preferCover;
    publish();
  }
  function dispose() {
    disposed = true;
    generation++;
    aheadTicket++;
  }
  return { update, arrive, fail, swap, dispose };
}
