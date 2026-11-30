<script>
  import { untrack } from "svelte";
  import { playback, session, ui, coverUrl as imageUrl } from "../lib/state.svelte.js";
  import { coverTone, toneSettled, warmCoverTone } from "../lib/covertone.svelte.js";
  import { haze, publishLight, publishHazeBackdrop, frost, watchFrost, watchShift } from "../lib/ambient.svelte.js";
  import { rgbOf, parseFrost, parseEdge, RESTRAINED } from "../lib/haze.js";
  import { layoutEdges, drawStrip, holdTwin } from "../lib/edges.js";
  import { frame } from "../lib/window-frame.svelte.js";

  /* =====================================================================
     THE HAZE — the layer

     One picture behind every panel: the playing record's light, drawn from
     the Canvas while the panel shows it and from the cover otherwise.

     It is rendered RARELY and changes on the compositor. A worker
     (lib/haze.worker.js) renders a still picture when something it depends
     on changes — the record, the panel's layout, the window's size — and
     the page shows it by fading a canvas in over the last one with a WAAPI
     opacity animation: every visible change runs at the display's frame
     rate with no script and no canvas work per frame. At rest nothing runs
     at all: no sampling, no worker, no uploads, a static backdrop.

     A change of record is one change with the art: the worker draws on the
     GPU in a few milliseconds, the picture is asked for as soon as the new
     cover (or Canvas) is there — which is when the art changes too — and it
     crossfades as the panel's picture does. It is one change, too: the
     panel decides once whether a record's light comes from its Canvas or
     its cover (lib/canvas.js) and holds this layer until it has, and the
     record's colour is waited for as briefly, so neither arrives a moment
     later to light the window a second time.

     A playing Canvas's first loop is looked at a few more times, about a
     second apart, and then never again: the type's light is the brightest
     the loop gets, and if the frame the haze was made of turns out to be
     unlike the rest of the loop, the loop's most typical frame replaces it
     over ten seconds — slow enough not to be seen as motion.

     Every picture has a frosted twin: the haze as the glass planes show it,
     rendered in the same pass (haze.js, frostOf) and clipped here to the
     planes that wear `use:frost` (ambient.svelte.js). The planes need no
     backdrop-filter, so nothing re-blurs the window when something in them
     moves; the twin fades with its haze as one layer.
     ===================================================================== */

  /** Crossfades: a new record with the art, on the panel's own crossfade
      of its picture (app.css, .np-video and .np-art: 600ms var(--ease));
      a layout change a touch slower; and the loop's settling is not meant
      to be watched. */
  const FADES = {
    first: { ms: 1600, easing: "cubic-bezier(0.4, 0, 0.2, 1)" },
    track: { ms: 600, easing: "cubic-bezier(0.2, 0, 0, 1)" },
    layout: { ms: 900, easing: "cubic-bezier(0.4, 0, 0.2, 1)" },
    settle: { ms: 10000, easing: "cubic-bezier(0.45, 0, 0.55, 1)" },
  };
  /** How long after a change of record its colour (coverTone, the tint) is
      waited for, so a picture is not drawn again for it a moment later. */
  const TONE_WAIT_MS = 500;
  /** The type's light over a picture it cannot measure: the brightest. */
  const UNKNOWN_LIGHT = { top: 1, bottom: 1 };
  /** A black first frame (a Canvas fading up) is skipped this many times. */
  const BLANK_TRIES = 6;
  /** Window pixels per haze pixel, and the most haze pixels across. The
      picture is seen through a light lens (haze.js, LENS), so it needs a
      real resolution: at two window pixels per haze pixel the compositor's
      bilinear upscale is finer than the lens and never shows its steps. */
  const DENSITY = 2;
  const MAX_W = 1000;
  /** The first loop is sampled at most this many times over at most this long. */
  const PASS_SAMPLES = 10;
  const PASS_MAX_MS = 12000;
  /** The harness can have the haze drawn on the CPU, the fallback, to check
      it: dev/ui-harness.html?real&haze=cpu. */
  const CPU_ONLY = Boolean(import.meta.env?.DEV) && new URLSearchParams(location.search).get("haze") === "cpu";

  const current = $derived(
    playback.current_index >= 0 ? (playback.queue[playback.current_index] ?? null) : null,
  );
  const trackKey = $derived(current?.id || current?.uri || "");
  const coverUrl = $derived(current?.cover_url ?? "");
  const tone = $derived(enabled && pageVisible ? coverTone(coverUrl, current?.album_id || current?.uri || "") : null);
  const tint = $derived(rgbOf(tone?.glow ?? "#000000"));
  const toneFinal = $derived(enabled && pageVisible && toneSettled(coverUrl));

  let enabled = $state(true);
  let reducedMotion = $state(false);
  let documentVisible = $state(!document.hidden);
  const pageVisible = $derived(documentVisible && !frame.minimized);
  $effect(() => {
    if (!enabled || !pageVisible || !playback.preload_uri) return;
    const uri = playback.preload_uri;
    const next = playback.queue[playback.upcoming[0]];
    // Usually O(1), including shuffle. A compact order and the hint can
    // arrive separately; only look farther when the actual hint changes
    // or its queue changes, never on a playback-position update.
    const row = next?.uri === uri ? next : playback.queue.find((r) => r.uri === uri);
    if (row?.cover_url && row.cover_url !== coverUrl) untrack(() => warmCoverTone(row.cover_url));
  });
  /** Bumped on every resize; the size itself is read when rendering. */
  let resized = $state(0);
  /** A Canvas whose frames cannot be read (served without CORS). */
  let unreadable = $state("");
  let layerEls = $state([]);
  let ambientEl = $state(null);
  let worker = $state.raw(null);

  $effect(() => {
    const media = window.matchMedia("(prefers-reduced-transparency: reduce)");
    const motion = window.matchMedia("(prefers-reduced-motion: reduce)");
    const updateMotion = () => (reducedMotion = motion.matches);
    const update = () => (enabled = !media.matches);
    const visibility = () => (documentVisible = !document.hidden);
    const resize = () => resized++;
    update();
    updateMotion();
    motion.addEventListener?.("change", updateMotion);
    media.addEventListener?.("change", update);
    document.addEventListener("visibilitychange", visibility);
    window.addEventListener("resize", resize);
    return () => {
      media.removeEventListener?.("change", update);
      motion.removeEventListener?.("change", updateMotion);
      document.removeEventListener("visibilitychange", visibility);
      window.removeEventListener("resize", resize);
    };
  });

  $effect(() => {
    if (reducedMotion) untrack(() => {
      for (const entry of stack) entry.anim?.finish();
    });
  });

  /** Counters, for the harness to read. Not state: nothing renders them. */
  const stats = import.meta.env.DEV ? { posts: 0, received: 0, renders: 0, uploads: 0, samples: 0, workerMs: 0, gpu: null, fades: [], settles: [] } : null;
  if (import.meta.env?.DEV) {
    window.__haze = stats;
    /* The harness can frost planes that do not wear the action yet. */
    let worn = [];
    stats.frostPlanes = (selector) => {
      for (const handle of worn) handle.destroy();
      worn = selector ? [...document.querySelectorAll(selector)].map((el) => frost(el)) : [];
      return worn.length;
    };
  }

  /* The frosted region: one clip for every layer's twin, set as a custom
     property so a change is one style write. */
  $effect(() => {
    const el = ambientEl;
    if (!el) return;
    const stop = watchFrost((clip, boxes) => {
      el.style.setProperty("--frost-clip", clip);
      layoutEdges(edgePlanes, boxes);
      for (const s of stack) paintEdges(s);
    });
    // A move between monitors can change the backing pixels without a
    // single plane changing in CSS px (and thus without a new frost clip).
    let resolution;
    const watchDensity = () => {
      if (resolution) {
        resolution.removeEventListener("change", watchDensity);
        for (const s of stack) paintEdges(s);
      }
      resolution = window.matchMedia(`(resolution: ${window.devicePixelRatio || 1}dppx)`);
      resolution.addEventListener("change", watchDensity);
    };
    watchDensity();
    return () => {
      stop();
      resolution.removeEventListener("change", watchDensity);
      edgePlanes.length = 0;
    };
  });

  /* ---- The edges (lib/edges.js) --------------------------------------------
     Each layer holds its picture's gathered twin and lays it into four
     strips per plane, as the frost lies under the planes. A plane's strips
     are drawn when the picture is shown and when that plane moves or
     changes size: never per frame otherwise, and a plane that did not
     change is not drawn again.

     While the panel's edge is dragged they take the picture as it was drawn,
     not as the drag slides it: a band a few pixels deep a little off the
     colour under it, for the length of a drag, is not seen, where following
     the slide redrew every strip of every plane on every frame. Only the
     planes the drag resizes are drawn, and on release every strip is drawn
     once where the picture now lies. */
  const edgePlanes = [];

  function paintEdges(entry, force = false) {
    const holder = entry.el.children[2];
    const twin = entry.twin;
    holder.hidden = !twin;
    if (!twin) return;
    const slid = dragEdge == null ? entry.shift : null;
    const view = { w: window.innerWidth || 1, h: window.innerHeight || 1, dpr: window.devicePixelRatio || 1, slide: slid };
    const at = `${slid ? `${slid.from},${slid.edge},${slid.stretch}` : ""}|${view.w}x${view.h}@${view.dpr}`;
    entry.drawn ??= [];
    let i = 0;
    edgePlanes.forEach(({ box, shape, strips }, p) => {
      // Earlier planes can gain or lose strips even when the total stays put.
      const key = `${i}|${box.x},${box.y},${shape}|${at}`;
      const same = !force && entry.drawn[p] === key;
      for (const strip of strips) {
        let canvas = holder.children[i++];
        if (!canvas) canvas = holder.appendChild(document.createElement("canvas"));
        if (same) continue;
        const s = canvas.style;
        const [x, y, w, h] = strip.rect;
        s.left = `${box.x + x}px`;
        s.top = `${box.y + y}px`;
        s.width = `${w}px`;
        s.height = `${h}px`;
        drawStrip(canvas, twin, box, strip, view);
      }
      entry.drawn[p] = key;
    });
    entry.drawn.length = edgePlanes.length;
    while (holder.children.length > i) holder.lastElementChild.remove();
  }

  function releaseEdges(entry) {
    entry.twin = null;
    entry.drawn = null;
    entry.el.children[2].hidden = true;
  }

  /** The planes' frost as the worker needs it, read from the glass tokens:
      the frost, and the gather at its edges (null with no edge filter). */
  function frostFor(geo) {
    const root = getComputedStyle(document.documentElement);
    const frost = parseFrost(root.getPropertyValue("--frost-plane"), geo.px);
    if (frost) frost.edge = parseEdge(root.getPropertyValue("--frost-edge"), root.getPropertyValue("--tint-pane"));
    return frost;
  }

  /* ---- The layers ---------------------------------------------------------
     Three stacked layers, each a haze canvas and its frosted twin clipped
     to the planes. A new picture goes into a free one, on top, and
     fades in over whatever is showing; once it is fully in, everything under
     it is hidden and free again. Three, so that a picture can arrive while
     another is still fading in (a track skipped during a crossfade, or a
     new record during the loop's slow settle) and simply fade in over the
     mix. A fourth arrival waits for a layer; only the latest is kept. */
  /** Visible layers, bottom to top: { el, anim, left, covered } — from the
      geometry the picture was drawn for: the panel's edge, and whether a
      Canvas covered the panel out to the window's right edge. */
  let stack = [];
  let queued = null;
  // One free layer keeps its immutable still. Its two display canvases
  // are already populated; only the gathered strip source lives longer.
  let retired = null;
  let z = 1;

  function discardQueued() {
    queued?.bitmap.close();
    queued?.frost?.close();
    queued = null;
  }

  function forgetRetired() {
    if (retired) releaseEdges(retired);
    retired = null;
  }

  function show(m) {
    const el = layerEls.find((c) => c && c !== retired?.el && !stack.some((s) => s.el === c)) ?? retired?.el;
    if (!el) {
      discardQueued();
      queued = m;
      return;
    }
    if (el === retired?.el) forgetRetired();
    const [hazeCanvas, frostClip] = el.children;
    const frostCanvas = frostClip.firstElementChild;
    hazeCanvas.getContext("bitmaprenderer").transferFromImageBitmap(m.bitmap);
    if (stats) stats.uploads++;
    frostClip.hidden = !m.frost;
    if (m.frost) {
      frostCanvas.getContext("bitmaprenderer").transferFromImageBitmap(m.frost);
      if (stats) stats.uploads++;
    }
    reveal({
      el, key: m.key, stillKey: asked.stillKey,
      left: asked.geo.left, covered: coversPanel(asked.geo),
      twin: m.frost && m.gather ? holdTwin(m.gather) : null,
      tone: m.tone ? `rgb(${m.tone[0]} ${m.tone[1]} ${m.tone[2]})` : "",
      grey: m.grey, light: m.light,
    }, lit ? m.fade : "first");
  }

  function reveal(entry, fade) {
    const el = entry.el;
    el.style.zIndex = String(++z);
    el.style.visibility = "visible";
    const { ms, easing } = FADES[fade];
    const duration = reducedMotion ? 0 : ms;
    const anim = el.animate([{ opacity: 0 }, { opacity: 1 }], { duration, easing, fill: "forwards" });
    entry.anim = anim;
    slide(entry, dragEdge);
    paintEdges(entry);
    stack.push(entry);
    publishHazeBackdrop(entry.el.children[0], entry.shift);
    haze.tone = entry.tone;
    lit = true;
    grey = entry.grey;
    blankTries = 0;
    lightKey = entry.key;
    measured(entry.light);
    if (asked.kind === "video" && fade !== "settle" && fade !== "layout") startPass(asked.el, entry.key);
    if (stats) stats.fades.push({ fade, ms: duration, at: Math.round(performance.now()), key: entry.key });
    anim.finished.then(
      () => {
        if (entry.anim !== anim) return;
        el.style.opacity = "1";
        entry.anim.cancel();
        entry.anim = null;
        for (const below of stack.splice(0, stack.indexOf(entry))) retire(below);
        if (queued) {
          const next = queued;
          queued = null;
          show(next);
        }
      },
      () => {},
    );
  }

  function retire(entry) {
    entry.anim?.cancel();
    entry.anim = null;
    entry.el.style.visibility = "hidden";
    entry.el.style.opacity = "0";
    slide(entry, null);
    if (entry.stillKey) {
      forgetRetired();
      retired = entry;
    } else {
      releaseEdges(entry);
    }
  }

  /* ---- The drag ------------------------------------------------------------
     While the panel's edge is dragged nothing is rendered: each picture on
     screen is slid so the seam it was drawn at stays on the edge
     (ambient.svelte.js, THE FROST, 5). A slide uncovers a strip at one side
     of the window; the picture is stretched about the seam just enough to
     cover it — the left side always, the right only where the panel shows
     the haze (a cover, or a Canvas that stops short of an edge). The
     frost's clip is the planes' own and stays put: only the pictures inside
     it move. When the drag ends the slides stay as they are, and go with
     their layers when the picture drawn for the new edge has faded in over
     them. */
  let dragEdge = null;

  /** A Canvas hid the haze under the whole panel, out to the window's edge. */
  function coversPanel(geo) {
    const v = geo?.immersive ? geo.video : null;
    return Boolean(v && v.y <= 0.5 && v.y + v.h >= geo.h - 0.5 && v.x + v.w >= geo.w - 0.5);
  }

  $effect(() => watchShift((edge, cancel) => {
    dragEdge = edge;
    if (edge != null || cancel) for (const entry of stack) slide(entry, edge);
    // Released or cancelled: the edges once, where the picture now lies.
    if (edge == null) {
      for (const entry of stack) paintEdges(entry, true);
      const top = stack.at(-1);
      if (top) publishHazeBackdrop(top.el.children[0], top.shift);
    }
  }));

  /** Slide a layer's pictures so their seam is at `edge`; null puts them
      back where they were drawn. */
  function slide(entry, edge) {
    const [hazeCanvas, frostClip] = entry.el.children;
    const canvases = [hazeCanvas, frostClip.firstElementChild];
    const vw = window.innerWidth || 1;
    const from = entry.left == null ? null : entry.left * vw;
    if (edge == null || from == null || Math.abs(edge - from) < 0.25) {
      for (const c of canvases) c.style.transform = "";
      entry.shift = null;
      return;
    }
    const stretch = edge > from
      ? edge / Math.max(1, from)
      : entry.covered ? 1 : (vw - edge) / Math.max(1, vw - from);
    const transform = `translateX(${(edge - from).toFixed(2)}px) scaleX(${stretch.toFixed(4)})`;
    const origin = `${from.toFixed(2)}px 0`;
    for (const c of canvases) {
      c.style.transformOrigin = origin;
      c.style.transform = transform;
    }
    // The edges take it when the drag is released (paintEdges).
    entry.shift = { from, edge, stretch };
  }

  /* ---- The worker -------------------------------------------------------- */

  /** The latest request; only its answer is shown. */
  let seq = 0;
  /** What the latest request was for: { key, kind, el, geo, tintKey }. */
  let asked = null;
  /** The source whose pixels the worker holds. */
  let held = null;
  let heldSeq = 0;
  /** A sampled loop retained in the worker until settle or source replacement. */
  let sampledKey = null;
  /** Share of the shown haze that took the record's tint: a tint change
      only re-renders a haze that has some of it. */
  let grey = 0;
  let lit = false;
  let blankTries = 0;
  let timer = 0;
  let toneUntil = 0;
  let lastTrack = "";
  let lastDiscrete = "";
  /** The source the type's light was last measured on. */
  let lightKey = "";

  function post(message, transfer = []) {
    if (stats) stats.posts++;
    worker.postMessage(message, transfer);
  }

  $effect(() => {
    session.accountEpoch; // never reactivate pictures or source pixels across accounts
    if (!enabled || !layerEls[0]) return;
    const w = new Worker(new URL("../lib/haze.worker.js", import.meta.url), { type: "module" });
    // Shader setup can outlive several source changes. Don't send a picture
    // the first real cover has already superseded while the worker starts.
    w.onmessage = ({ data: m }) => {
      if (m.type === "ready") worker = w;
      else receive(m);
    };
    w.postMessage({ type: "init", cpu: CPU_ONLY });
    return () => {
      seq++;
      w.onmessage = null;
      w.terminate();
      worker = null;
      stopPass();
      clearTimeout(timer);
      timer = 0;
      discardQueued();
      for (const entry of stack) retire(entry);
      stack = [];
      publishHazeBackdrop(null);
      forgetRetired();
      sampledKey = null;
      asked = held = null;
      lit = false;
      lastDiscrete = "";
    };
  });

  function receive(m) {
    if (stats) stats.received++;
    switch (m.type) {
      case "haze": {
        if (stats) {
          stats.renders++;
          stats.workerMs += m.ms;
          stats.gpu = m.gpu;
          if (m.distance !== undefined) stats.settles.push(+m.distance.toFixed(3));
        }
        // A blank frame for the held source can clear `asked` (and schedule a
        // fresh read) after a newer layout-only render was already posted.
        if (m.seq !== seq || !asked) {
          m.bitmap.close();
          m.frost?.close();
          return;
        }
        show(m);
        return;
      }
      case "blank":
        // A hit doesn't change the worker's source. Neither did this
        // rejected frame, even if a newer layout or still superseded it.
        if (m.seq !== heldSeq) return;
        const rejected = held;
        held = null;
        if (asked?.key !== rejected) return;
        asked = null;
        blankTries++;
        schedule(150);
        return;
      case "light":
        if (m.key === lightKey) measured(m.light);
        return;
      case "done":
        if (stats && m.distance !== undefined) stats.settles.push(+m.distance.toFixed(3));
        if (m.key === lightKey) measured(m.light);
        return;
    }
  }

  /* ---- Sources ----------------------------------------------------------- */

  /** Prepare the image request in parallel with the Canvas decision so a
      late/missing/unreadable video never adds another fetch to the fallback.
      Only the winning still needs a transferable full-size bitmap. */
  let still = $state.raw(null);
  let failedCover = $state.raw(null);
  const hasCurrent = $derived(Boolean(current));

  $effect(() => {
    if (!enabled || !pageVisible || !hasCurrent) return;
    const epoch = session.accountEpoch;
    const url = coverUrl;
    if (!url) return;
    if (untrack(() => still?.epoch === epoch && still.key === url)) return;
    if (untrack(() => failedCover?.epoch === epoch && failedCover.url === url)) return;
    failedCover = null;
    const img = new Image();
    img.crossOrigin = "anonymous";
    img.decoding = "async";
    img.onload = () => { still = { kind: "still", key: url, url, source: img, epoch }; };
    img.onerror = () => { failedCover = { url, epoch }; };
    img.src = imageUrl(url);
    return () => {
      img.onload = img.onerror = null;
      // A completed image is still the input for layout/track returns.
      if (!img.complete) img.removeAttribute("src");
    };
  });

  /* Only generated/error artwork depends on the palette. A successful cover
     is decoded once, not again when its extracted hue arrives. */
  $effect(() => {
    if (!enabled || !pageVisible || !hasCurrent) return;
    const url = coverUrl;
    const epoch = session.accountEpoch;
    if (url && (failedCover?.url !== url || failedCover.epoch !== epoch)) return;
    const colours = [tone.tileA, tone.tileB];
    const key = `tile:${colours.join(":")}`;
    if (untrack(() => still?.epoch === epoch && still.url === url && still.key === key)) return;
    const c = Object.assign(document.createElement("canvas"), { width: 16, height: 16 });
    const g = c.getContext("2d");
    const ramp = g.createLinearGradient(0, 0, 16, 16);
    ramp.addColorStop(0, colours[0]);
    ramp.addColorStop(1, colours[1]);
    g.fillStyle = ramp;
    g.fillRect(0, 0, 16, 16);
    still = { kind: "still", key, url, source: c, epoch };
  });
  $effect(() => {
    if (!enabled || !hasCurrent) {
      still = null;
      failedCover = null;
    }
  });

  /** The Canvas while the panel shows it, the haze is lit from it, and its
      frames can be read. */
  const video = $derived(haze.video && haze.video.currentSrc !== unreadable ? haze.video : null);
  /** The panel shows a Canvas this haze is not drawn from — one whose
      frames cannot be read, or one that arrived after the record's light
      was taken from the cover: its brightness is unknown, and nothing
      measured on the haze speaks for it. Not while the panel holds the
      last record's picture (haze.awaiting): the light measured on it,
      under this haze, still stands. */
  const foreign = $derived(ui.immersive && !video && !haze.awaiting);
  /** The type's light as last measured on the picture shown. */
  let lastLight = null;
  function measured(light) {
    if (light) lastLight = light;
    if (!foreign) publishLight(light);
  }
  $effect(() => {
    const unknown = foreign;
    untrack(() => publishLight(unknown ? UNKNOWN_LIGHT : lastLight));
  });

  /* ---- When to render -------------------------------------------------- */

  function geometry() {
    const vw = window.innerWidth || 1;
    const vh = window.innerHeight || 1;
    const w = Math.round(Math.min(MAX_W, Math.max(200, vw / DENSITY)));
    const h = Math.max(1, Math.round((w * vh) / vw));
    const px = vw / w;
    const left = haze.anchor ? haze.anchor.left : null;
    /* The video's rect on screen, in haze pixels: the haze carries the
       picture on from exactly where the video shows it. Only while it is
       drawn from the video: a haze lit from the cover keeps the cover's
       layout under a Canvas that arrived later, rather than being laid out
       again around a picture it was not made of. */
    const v = left != null && video ? haze.anchor.video : null;
    const rect = v ? { x: v.x / px, y: v.y / px, w: v.w / px, h: v.h / px } : null;
    return { w, h, px, left, video: rect, immersive: Boolean(rect) };
  }

  function sameGeo(a, b) {
    return Boolean(a && b) && a.w === b.w && a.h === b.h && a.immersive === b.immersive &&
      (a.left == null) === (b.left == null) && Math.abs((a.left ?? 0) - (b.left ?? 0)) < 0.004 &&
      sameRect(a.video, b.video);
  }

  /** The same video rect, to within half a haze pixel. */
  function sameRect(a, b) {
    if (!a || !b) return a === b;
    return ["x", "y", "w", "h"].every((k) => Math.abs(a[k] - b[k]) < 0.5);
  }

  /** What the haze should be made of now, or that it should wait. */
  function desired(geo) {
    /* The record's colour tints the picture, so the first one waits for it
       (briefly) rather than being drawn again when it lands. */
    if (!toneFinal && performance.now() < toneUntil) return { kind: "wait", until: toneUntil };
    const el = video;
    if (el && el.readyState >= 2) return { kind: "video", key: `video:${el.currentSrc}`, el };
    /* While the panel decides what this record's light comes from (a
       bounded wait, lib/canvas.js), the haze holds the last record's. */
    if (haze.awaiting && geo.left != null) return { kind: "wait" };
    if (still && still.url === coverUrl && still.epoch === session.accountEpoch) return still;
    return { kind: "wait" };
  }

  /* Everything the picture depends on. A discrete change — the record, the
     source, the layout's shape, the colour — is answered at once, in the
     next task, once whatever changed with it has landed; the continuous
     ones (a window being resized, the panel's edge moving with it) wait
     until they stop. */
  $effect(() => {
    const deps = [
      worker,
      trackKey,
      video?.currentSrc ?? "",
      still?.key ?? "",
      haze.anchor?.left ?? null,
      haze.anchor?.video ?? null,
      ui.immersive,
      haze.awaiting,
      resized,
      tint.join(","),
      pageVisible,
      toneFinal,
    ];
    untrack(() => {
      if (trackKey !== lastTrack) {
        toneUntil = performance.now() + TONE_WAIT_MS;
        blankTries = 0;
      }
      lastTrack = trackKey;
      if (!deps[0]) return;
      if (!pageVisible) {
        haltPass();
        return;
      }
      armPass();
      const discrete = [deps[1], deps[2], deps[3], deps[4] == null, deps[5] == null, deps[6], deps[7], deps[9], deps[11]].join("|");
      schedule(discrete !== lastDiscrete ? 0 : 250);
      lastDiscrete = discrete;
    });
  });

  function schedule(delay) {
    clearTimeout(timer);
    timer = setTimeout(flush, Math.max(0, delay));
  }

  function flush() {
    timer = 0;
    if (!worker || !pageVisible) return;
    const geo = geometry();
    const want = desired(geo);
    if (want.kind === "wait") {
      if (want.until) schedule(want.until - performance.now());
      return;
    }
    const tintKey = tint.join(",");
    const newSource = want.key !== asked?.key;
    const newGeo = !sameGeo(geo, asked?.geo);
    const newTint = tintKey !== asked?.tintKey && grey > 0.04;
    if (!newSource && !newGeo && !newTint) return;
    render(want, geo, tintKey, newSource ? "track" : "layout");
  }

  const VIDEO_FRAME_RETRIES = 5;
  let videoFrameRetries = { src: "", count: 0 };

  async function render(want, geo, tintKey, fade) {
    const owner = worker;
    if (!owner) return;
    const id = ++seq;
    discardQueued();
    const enteringVideo = want.kind === "video" && asked?.el !== want.el;
    const message = {
      type: "render",
      seq: id,
      key: want.key,
      fade,
      geo,
      tint: [...tint],
      scale: geo.left == null ? RESTRAINED : 1,
      frost: frostFor(geo),
    };
    // Deliberately exact: the live layout tolerance in sameGeo is not a
    // cache key. The protocol's cover URLs are immutable; generated tiles
    // name their exact two colours. Live/settle frames never get a key.
    const stillKey = want.kind === "still" ? JSON.stringify([want.key, geo, tintKey, message.scale, message.frost]) : null;
    asked = { key: want.key, kind: want.kind, el: want.el, geo, tintKey, stillKey };
    if (stillKey && retired?.stillKey === stillKey) {
      stopPass();
      if (sampledKey !== null) {
        post({ type: "dropLoop", key: sampledKey });
        sampledKey = null;
      }
      const entry = retired;
      retired = null;
      reveal(entry, fade);
      return; // held/heldSeq describe worker pixels, not display canvases
    }
    const transfer = [];
    if (want.key !== held || enteringVideo) {
      stopPass();
      if (want.kind === "video") {
        let frame;
        const src = want.el.currentSrc;
        try {
          frame = new VideoFrame(want.el);
          if (videoFrameRetries.src === src) videoFrameRetries.count = 0;
        } catch (error) {
          asked = null;
          if (error?.name === "SecurityError" || error?.name === "ReferenceError" || error?.name === "NotSupportedError") {
            /* A cross-origin Canvas without CORS or an environment lacking
               VideoFrame support: its light falls back to the cover. */
            unreadable = src;
          } else {
            const count = videoFrameRetries.src === src ? videoFrameRetries.count + 1 : 1;
            videoFrameRetries = { src, count };
            if (count >= VIDEO_FRAME_RETRIES) unreadable = src;
            else schedule(150);
          }
          return;
        }
        message.source = frame;
        message.video = true;
        message.allowBlank = want.el.paused || blankTries >= BLANK_TRIES;
        transfer.push(frame);
      } else {
        const bitmap = await createImageBitmap(want.source).catch(() => null);
        if (id !== seq || worker !== owner) return bitmap?.close();
        if (!pageVisible || desired(geo) !== want) {
          bitmap?.close();
          asked = null;
          return;
        }
        if (!bitmap && want.key === want.url) {
          failedCover = { url: want.url, epoch: want.epoch };
          asked = null;
          return;
        }
        message.source = bitmap;
        if (bitmap) transfer.push(bitmap);
        else asked.stillKey = null; // the worker can still draw its solid fallback
      }
      heldSeq = id;
      sampledKey = null;
      held = want.key;
    }
    owner.postMessage(message, transfer);
    if (stats) stats.posts++;
  }

  /* ---- The first loop ------------------------------------------------------ */

  let pass = null;

  function startPass(el, key) {
    stopPass();
    const loopMs = Number.isFinite(el.duration) && el.duration > 0 ? el.duration * 1000 : 8000;
    const span = Math.min(loopMs, PASS_MAX_MS);
    pass = { el, key, span, every: Math.min(1500, Math.max(500, span / 8)), covered: 0, taken: 0, timer: 0, vfc: 0 };
    el.addEventListener("play", armPass);
    el.addEventListener("pause", haltPass);
    armPass();
  }

  /* One frame per interval of PLAYED time: a paused Canvas presents no
     frames, and the pass waits for it (the panel pauses it whenever the
     window loses focus or the details cover it). */
  function armPass() {
    const p = pass;
    if (!p || p.timer || p.vfc || p.el.paused || !pageVisible) return;
    p.timer = setTimeout(() => {
      p.timer = 0;
      if (pass !== p || p.el.paused || !pageVisible) return;
      p.vfc = p.el.requestVideoFrameCallback(() => {
        p.vfc = 0;
        if (pass !== p || !worker || !pageVisible) return;
        let frame;
        try {
          frame = new VideoFrame(p.el);
        } catch {
          return stopPass();
        }
        if (stats) stats.samples++;
        post({ type: "sample", key: p.key, frame, geo: geometry() }, [frame]);
        sampledKey = p.key;
        p.covered += p.every;
        p.taken++;
        if (p.covered >= p.span || p.taken >= PASS_SAMPLES) finishPass();
        else armPass();
      });
    }, p.every);
  }

  function haltPass() {
    const p = pass;
    if (!p) return;
    clearTimeout(p.timer);
    if (p.vfc) p.el.cancelVideoFrameCallback(p.vfc);
    p.timer = p.vfc = 0;
  }

  function stopPass() {
    const p = pass;
    if (!p) return;
    haltPass();
    p.el.removeEventListener("play", armPass);
    p.el.removeEventListener("pause", haltPass);
    pass = null;
  }

  /* The settle is answered under the current request's number: it is only
     shown if nothing newer has been asked for since, and anything newer is
     rendered from whichever frame the worker settled on. */
  function finishPass() {
    const p = pass;
    stopPass();
    if (asked?.key !== p.key) return;
    post({
      type: "settle",
      seq,
      key: p.key,
      fade: "settle",
      geo: asked.geo,
      tint: [...tint],
      scale: 1,
      frost: frostFor(asked.geo),
    });
    sampledKey = null;
  }
</script>

{#if enabled}
  <div class="ambient" aria-hidden="true" bind:this={ambientEl}>
    {#each [0, 1, 2] as i (i)}
      <div class="layer" bind:this={layerEls[i]}>
        <canvas width="1" height="1"></canvas>
        <div class="frost" hidden><canvas width="1" height="1"></canvas></div>
        <div class="edges" hidden></div>
      </div>
    {/each}
  </div>
{/if}

<style>
  /* Behind everything, stretched over the window by the compositor: each
     picture is half the window's size (DENSITY), its frost a quarter, and
     both are already blurred, so the bilinear upscale is all the smoothing
     they need. The layers only ever
     change opacity, on the compositor, and are hidden once covered. Each
     layer's frosted twin lies over its haze, cut to the planes by its own
     box, so a picture slid during a drag (slide) moves under the cut. */
  .ambient {
    position: fixed;
    inset: 0;
    z-index: 0;
    pointer-events: none;
    background: var(--bg-0);
  }
  .layer {
    position: absolute;
    inset: 0;
    opacity: 0;
    visibility: hidden;
    will-change: opacity;
  }
  canvas,
  .frost {
    position: absolute;
    inset: 0;
    width: 100%;
    height: 100%;
  }
  .frost {
    clip-path: var(--frost-clip, inset(50%));
  }
  .frost[hidden],
  .edges[hidden] {
    display: none;
  }
  /* The planes' edge strips (lib/edges.js), laid by paintEdges. */
  .edges > :global(canvas) {
    position: absolute;
  }
</style>
