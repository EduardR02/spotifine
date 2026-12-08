<script>
  import { tick, untrack } from "svelte";
  import { playback, session, ui, coverUrl as imageUrl } from "../lib/state.svelte.js";
  import { coverTone, warmCoverTone } from "../lib/covertone.svelte.js";
  import { haze, publishLight, publishHazeBackdrop, frost, watchFrost, refreshFrost, watchShift, transparency } from "../lib/ambient.svelte.js";
  import { rgbOf, parseFrost, parseEdge, RESTRAINED } from "../lib/haze.js";
  import { layoutEdges, drawStrip, holdTwin } from "../lib/edges.js";
  import { frame } from "../lib/window-frame.svelte.js";

  // Worker-rendered ambient haze with compositor WAAPI crossfades and frosted glass twins.
  const FADES = {
    first: { ms: 500, easing: "cubic-bezier(0.2, 0, 0, 1)" },
    track: { ms: 600, easing: "cubic-bezier(0.2, 0, 0, 1)" },
    layout: { ms: 900, easing: "cubic-bezier(0.4, 0, 0.2, 1)" },
    settle: { ms: 10000, easing: "cubic-bezier(0.45, 0, 0.55, 1)" },
  };
  const UNKNOWN_LIGHT = { top: 1, bottom: 1 };
  const BLANK_TRIES = 6;
  const DENSITY = 2;
  const MAX_W = 1000;
  const PASS_SAMPLES = 10;
  const PASS_MAX_MS = 12000;

  const current = $derived(
    playback.current_index >= 0 ? (playback.queue[playback.current_index] ?? null) : null,
  );
  const trackKey = $derived(current?.id || current?.uri || "");
  const coverUrl = $derived(current?.cover_url ?? "");
  const tone = $derived(enabled && frame.visible ? coverTone(coverUrl, current?.album_id || current?.uri || "") : null);
  const tint = $derived(rgbOf(tone?.glow ?? "#000000"));

  const enabled = $derived(!transparency.reduced);
  $effect(() => {
    if (!enabled || !frame.visible || !playback.preload_uri) return;
    const uri = playback.preload_uri;
    const next = playback.queue[playback.upcoming[0]];
    const row = next?.uri === uri ? next : playback.queue.find((r) => r.uri === uri);
    if (row?.cover_url && row.cover_url !== coverUrl) untrack(() => warmCoverTone(row.cover_url));
  });
  let resized = $state(0);
  let unreadable = $state("");
  let layerEls = $state([]);
  let ambientEl = $state(null);
  let worker = $state.raw(null);

  $effect(() => {
    const resize = () => resized++;
    window.addEventListener("resize", resize);
    return () => window.removeEventListener("resize", resize);
  });

  $effect(() => {
    if (frame.reducedMotion) untrack(() => {
      for (const entry of stack) entry.anim?.finish();
    });
  });

  // Dev harness telemetry and plane-frost helper.
  const stats = import.meta.env.DEV ? { posts: 0, received: 0, renders: 0, uploads: 0, samples: 0, stripBakes: 0, workerMs: 0, gpu: null, fades: [], settles: [] } : null;
  if (import.meta.env?.DEV) {
    window.__haze = stats;
    let worn = [];
    stats.frostPlanes = (selector) => {
      for (const handle of worn) handle.destroy();
      worn = selector ? [...document.querySelectorAll(selector)].map((el) => frost(el)) : [];
      return worn.length;
    };
  }

  $effect(() => {
    const el = ambientEl;
    if (!el) return;
    const stop = watchFrost((clip, boxes) => {
      el.style.setProperty("--frost-clip", clip);
      layoutEdges(edgePlanes, boxes);
      if (!edgeFlush) for (const s of stack) paintEdges(s);
    });
    return () => {
      stop();
      edgePlanes.length = 0;
    };
  });

  $effect(() => {
    frame.dpr;
    untrack(() => {
      for (const s of stack) paintEdges(s);
    });
  });

  const edgePlanes = [];

  function paintEdges(entry) {
    const holder = entry.el.children[2];
    const twin = entry.twin;
    holder.hidden = !twin;
    if (!twin) return;
    const sliding = dragEdge !== null;
    const slid = entry.shift;
    const view = sliding ? null : { w: window.innerWidth || 1, h: window.innerHeight || 1, dpr: frame.dpr, slide: slid };
    const at = view && `${slid ? `${slid.from},${slid.edge},${slid.stretch}` : ""}|${view.w}x${view.h}@${view.dpr}`;
    entry.placed ??= [];
    entry.drawn ??= [];
    let i = 0;
    edgePlanes.forEach(({ box, shape, strips }, p) => {
      const position = `${i}|${box.x},${box.y},${shape}`;
      const key = view && `${position}|${at}`;
      const moved = entry.placed[p] !== position;
      const bake = !sliding && entry.drawn[p] !== key;
      for (const strip of strips) {
        let canvas = holder.children[i++];
        const fresh = !canvas;
        if (fresh) {
          if (sliding) continue; // Only stretch pixels that have already been baked.
          canvas = holder.appendChild(document.createElement("canvas"));
        }
        if (canvas.hidden) canvas.hidden = false;
        if (moved || fresh) {
          const [x, y, w, h] = strip.rect;
          Object.assign(canvas.style, {
            left: `${box.x + x}px`,
            top: `${box.y + y}px`,
            width: `${w}px`,
            height: `${h}px`,
          });
        }
        if (bake || fresh) {
          drawStrip(canvas, twin, box, strip, view);
          if (stats) stats.stripBakes++;
        }
      }
      entry.placed[p] = position;
      if (!sliding) entry.drawn[p] = key;
    });
    entry.placed.length = edgePlanes.length;
    if (sliding) {
      for (; i < holder.children.length; i++) holder.children[i].hidden = true;
    } else {
      entry.drawn.length = edgePlanes.length;
      while (holder.children.length > i) holder.lastElementChild.remove();
    }
  }

  function releaseEdges(entry) {
    entry.twin = null;
    entry.placed = null;
    entry.drawn = null;
    const holder = entry.el.children[2];
    holder.hidden = true;
    for (const c of holder.children) {
      c.width = 0;
      c.height = 0;
    }
  }

  let frostTokenCache = null;

  function frostTokens() {
    const reduced = transparency.reduced;
    if (frostTokenCache && frostTokenCache.reduced === reduced) return frostTokenCache;
    const root = getComputedStyle(document.documentElement);
    const plane = parseFrost(root.getPropertyValue("--frost-plane"), 1);
    const edge = plane ? parseEdge(root.getPropertyValue("--frost-edge"), root.getPropertyValue("--tint-pane")) : null;
    frostTokenCache = { reduced, plane, edge };
    return frostTokenCache;
  }

  function frostFor(geo) {
    const { plane, edge } = frostTokens();
    if (!plane) return null;
    return {
      sigma: plane.sigma / geo.px,
      saturate: plane.saturate,
      brightness: plane.brightness,
      edge,
    };
  }

  // Three stacked compositor layers: active, fading-in, and one spare for overlapping transitions.
  let stack = [];
  let queued = null;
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
    hazeCanvas.getContext("bitmaprenderer").transferFromImageBitmap(m.bitmap);
    if (stats) stats.uploads++;
    frostClip.hidden = !m.frost;
    if (m.frost) {
      frostClip.firstElementChild.getContext("bitmaprenderer").transferFromImageBitmap(m.frost);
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
    const duration = frame.reducedMotion ? 0 : ms;
    if (duration > 0) el.style.willChange = "opacity";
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
        el.style.willChange = "";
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
    entry.el.style.willChange = "";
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

  // Slide existing layers while dragging the panel seam; repaint edges once on release.
  let dragEdge = null;
  let edgeFlush = null;

  function coversPanel(geo) {
    const v = geo?.immersive ? geo.video : null;
    return Boolean(v && v.y <= 0.5 && v.y + v.h >= geo.h - 0.5 && v.x + v.w >= geo.w - 0.5);
  }

  $effect(() => {
    const stop = watchShift((edge) => {
      if (edge != null) {
        edgeFlush = null;
        dragEdge = edge;
        for (const entry of stack) slide(entry, edge);
        return;
      }
      if (dragEdge == null || edgeFlush) return;
      const flush = tick().then(() => {
        if (edgeFlush !== flush) return;
        refreshFrost();
        edgeFlush = dragEdge = null;
        for (const entry of stack) paintEdges(entry);
        const top = stack.at(-1);
        if (top) publishHazeBackdrop(top.el.children[0], top.shift);
      });
      edgeFlush = flush;
    });
    return () => {
      edgeFlush = dragEdge = null;
      stop();
    };
  });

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
    entry.shift = { from, edge, stretch };
  }

  let seq = 0;
  let asked = null;
  let held = null;
  let heldSeq = 0;
  let sampledKey = null;
  let grey = 0;
  let lit = false;
  let blankTries = 0;
  let timer = 0;
  let scheduleToken = 0;
  let lastTrack = "";
  let lastDiscrete = "";
  let lightKey = "";

  function post(message, transfer = [], target = worker) {
    if (stats) stats.posts++;
    target.postMessage(message, transfer);
  }

  $effect(() => {
    session.accountEpoch; // never reactivate pictures or source pixels across accounts
    if (!enabled || !layerEls[0]) return;
    const w = new Worker(new URL("../lib/haze.worker.js", import.meta.url), { type: "module" });
    w.onmessage = ({ data: m }) => {
      if (m.type === "ready") worker = w;
      else receive(m);
    };
    w.postMessage({ type: "init" });
    return () => {
      seq++;
      w.onmessage = null;
      w.terminate();
      worker = null;
      stopPass();
      clearTimeout(timer);
      timer = 0;
      scheduleToken++;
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
        if (m.seq !== seq || !asked) {
          m.bitmap.close();
          m.frost?.close();
          return;
        }
        show(m);
        return;
      }
      case "blank": {
        if (m.seq !== heldSeq) return;
        const rejected = held;
        held = null;
        if (asked?.key !== rejected) return;
        asked = null;
        blankTries++;
        schedule(150);
        return;
      }
      case "light":
        if (m.key === lightKey) measured(m.light);
        return;
      case "done":
        if (stats && m.distance !== undefined) stats.settles.push(+m.distance.toFixed(3));
        if (m.key === lightKey) measured(m.light);
        return;
    }
  }

  let still = $state.raw(null);
  let failedCover = $state.raw(null);
  const hasCurrent = $derived(Boolean(current));
  const video = $derived(haze.video && haze.video.currentSrc !== unreadable ? haze.video : null);

  $effect(() => {
    if (!enabled || !frame.visible || !hasCurrent || video || haze.awaiting) return;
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
      if (!img.complete) img.removeAttribute("src");
    };
  });

  $effect(() => {
    if (!enabled || !frame.visible || !hasCurrent) return;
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

  const foreign = $derived(ui.immersive && !video && !haze.awaiting);
  let lastLight = null;
  function measured(light) {
    if (light) lastLight = light;
    if (!foreign) publishLight(light);
  }
  $effect(() => {
    const unknown = foreign;
    untrack(() => publishLight(unknown ? UNKNOWN_LIGHT : lastLight));
  });

  function geometry() {
    const vw = window.innerWidth || 1;
    const vh = window.innerHeight || 1;
    const w = Math.round(Math.min(MAX_W, Math.max(200, vw / DENSITY)));
    const h = Math.max(1, Math.round((w * vh) / vw));
    const px = vw / w;
    const left = haze.anchor ? haze.anchor.left : null;
    const v = left != null && video ? haze.anchor.video : null;
    const rect = v ? { x: v.x / px, y: v.y / px, w: v.w / px, h: v.h / px } : null;
    return { w, h, px, left, video: rect, immersive: Boolean(rect) };
  }

  function sameGeo(a, b) {
    return Boolean(a && b) && a.w === b.w && a.h === b.h && a.immersive === b.immersive &&
      (a.left == null) === (b.left == null) && Math.abs((a.left ?? 0) - (b.left ?? 0)) < 0.004 &&
      sameRect(a.video, b.video);
  }

  function sameRect(a, b) {
    if (!a || !b) return a === b;
    return ["x", "y", "w", "h"].every((k) => Math.abs(a[k] - b[k]) < 0.5);
  }

  function desired(geo) {
    const el = video;
    if (el && el.readyState >= 2) return { kind: "video", key: `video:${el.currentSrc}`, el };
    if (haze.awaiting && geo.left != null) return { kind: "wait" };
    if (still && still.url === coverUrl && still.epoch === session.accountEpoch) return still;
    return { kind: "wait" };
  }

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
      frame.visible,
    ];
    untrack(() => {
      if (trackKey !== lastTrack) blankTries = 0;
      lastTrack = trackKey;
      if (!deps[0]) return;
      if (!frame.visible) {
        haltPass();
        return;
      }
      armPass();
      const discrete = [deps[1], deps[2], deps[3], deps[4] == null, deps[5] == null, deps[6], deps[7], deps[9]].join("|");
      schedule(discrete !== lastDiscrete ? 0 : 250);
      lastDiscrete = discrete;
    });
  });

  function schedule(delay) {
    clearTimeout(timer);
    timer = 0;
    const token = ++scheduleToken;
    if (delay <= 0) {
      queueMicrotask(() => {
        if (token === scheduleToken) flush();
      });
    } else {
      timer = setTimeout(() => {
        timer = 0;
        if (token === scheduleToken) flush();
      }, delay);
    }
  }

  function flush() {
    timer = 0;
    if (!worker || !frame.visible) return;
    const geo = geometry();
    const want = desired(geo);
    if (want.kind === "wait") return;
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
        let vf;
        const src = want.el.currentSrc;
        try {
          vf = new VideoFrame(want.el);
          if (videoFrameRetries.src === src) videoFrameRetries.count = 0;
        } catch (error) {
          asked = null;
          if (error?.name === "SecurityError" || error?.name === "ReferenceError" || error?.name === "NotSupportedError") {
            unreadable = src;
          } else {
            const count = videoFrameRetries.src === src ? videoFrameRetries.count + 1 : 1;
            videoFrameRetries = { src, count };
            if (count >= VIDEO_FRAME_RETRIES) unreadable = src;
            else schedule(150);
          }
          return;
        }
        message.source = vf;
        message.video = true;
        message.allowBlank = want.el.paused || blankTries >= BLANK_TRIES;
        transfer.push(vf);
      } else {
        const bitmap = await createImageBitmap(want.source).catch(() => null);
        if (id !== seq || worker !== owner) return bitmap?.close();
        if (!frame.visible || desired(geo) !== want) {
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
        else asked.stillKey = null;
      }
      heldSeq = id;
      sampledKey = null;
      held = want.key;
    }
    post(message, transfer, owner);
  }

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

  function armPass() {
    const p = pass;
    if (!p || p.timer || p.vfc || p.el.paused || !frame.visible) return;
    p.timer = setTimeout(() => {
      p.timer = 0;
      if (pass !== p || p.el.paused || !frame.visible) return;
      p.vfc = p.el.requestVideoFrameCallback(() => {
        p.vfc = 0;
        if (pass !== p || !worker || !frame.visible) return;
        let vf;
        try {
          vf = new VideoFrame(p.el);
        } catch {
          return stopPass();
        }
        if (stats) stats.samples++;
        post({ type: "sample", key: p.key, frame: vf, geo: geometry() }, [vf]);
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
  .edges > :global(canvas) {
    position: absolute;
  }
</style>
