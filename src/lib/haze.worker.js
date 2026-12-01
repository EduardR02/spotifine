/* =====================================================================
   THE HAZE — off-main-thread WebGL2 worker

   Reads a source once into PROBE-scaled pixels, caches it for relayouts,
   and renders haze/frost/gather bitmaps via haze-gl.js on demand.
   ===================================================================== */

import {
  solidSource,
  framing,
  isBlank,
  lightOf,
  signatureOf,
  sigDistance,
  medoid,
  PROBE,
  SETTLE_DISTANCE,
} from "./haze.js";
import { createGlHaze } from "./haze-gl.js";

/* Downscale on the GPU before CPU readback to avoid pulling full 720×1280 video frames. */
const probe = new OffscreenCanvas(PROBE, PROBE);
const probeCtx = probe.getContext("2d");
probeCtx.imageSmoothingQuality = "high";
const read = new OffscreenCanvas(PROBE, PROBE).getContext("2d", { willReadFrequently: true });

let gpu = null;
let kept = null;
let loop = null;
let seed = 1;

function readSource(source) {
  const sw = source.displayWidth || source.width;
  const sh = source.displayHeight || source.height;
  if (!sw || !sh) return undefined;
  const k = PROBE / Math.max(sw, sh);
  const w = Math.max(8, Math.round(sw * k));
  const h = Math.max(8, Math.round(sh * k));
  probeCtx.clearRect(0, 0, w, h);
  probeCtx.drawImage(source, 0, 0, w, h);
  try {
    read.clearRect(0, 0, w, h);
    read.drawImage(probe, 0, 0, w, h, 0, 0, w, h);
    return { data: read.getImageData(0, 0, w, h).data, w, h };
  } catch {
    /* Resizing clears origin-clean taint flags on both canvases for the next source. */
    probe.width = PROBE;
    read.canvas.width = PROBE;
    probeCtx.imageSmoothingQuality = "high";
    return null;
  }
}

const max = (a, b) => ({ top: Math.max(a.top, b.top), bottom: Math.max(a.bottom, b.bottom) });
const UNKNOWN = { top: 1, bottom: 1 };

function renderOnGpu(src, m, options) {
  if (!gpu) return null;
  try {
    return gpu.render(src, m.geo, m.tint, options);
  } catch (error) {
    console.warn("haze: GPU render failed.", error);
    gpu = false;
    return null;
  }
}

function paint(m, src, seen = null, distance = undefined) {
  const t0 = performance.now();
  const source = src ?? solidSource(m.tint);
  const out = renderOnGpu(source, m, { scale: m.scale, seed: seed++, frost: m.frost ?? null });
  if (!out) return;
  const light = !src ? UNKNOWN : seen ? max(seen, out.light) : out.light;
  postMessage(
    {
      type: "haze",
      seq: m.seq,
      key: m.key,
      fade: m.fade,
      bitmap: out.bitmap,
      frost: out.frost,
      gather: out.gather,
      tone: out.tone,
      grey: out.grey,
      light,
      distance,
      gpu: true,
      ms: performance.now() - t0,
    },
    [out.bitmap, out.frost, out.gather?.data.buffer].filter(Boolean),
  );
}

onmessage = ({ data: m }) => {
  switch (m.type) {
    case "init": {
      try {
        gpu = createGlHaze() ?? false;
      } catch (error) {
        console.warn("haze: WebGL2 unavailable.", error);
        gpu = false;
      }
      postMessage({ type: "ready" });
      break;
    }
    case "render": {
      if (m.source !== undefined) {
        const src = m.source ? readSource(m.source) : null;
        m.source?.close();
        if (src === undefined) break;
        if (src && m.video && !m.allowBlank && isBlank(src)) {
          postMessage({ type: "blank", seq: m.seq });
          break;
        }
        if (kept?.key !== m.key) loop = null;
        kept = { key: m.key, src };
      }
      if (kept?.key !== m.key) break;
      paint(m, kept.src, loop?.key === m.key ? loop.light : null);
      break;
    }
    case "sample": {
      const src = kept?.key === m.key && kept.src ? readSource(m.frame) : null;
      m.frame.close();
      if (!src) break;
      const light = lightOf(src, framing(src, m.geo).shown);
      if (loop?.key !== m.key) {
        loop = { key: m.key, frames: [kept.src], light: lightOf(kept.src, framing(kept.src, m.geo).shown) };
      }
      const before = loop.light;
      loop.frames.push(src);
      loop.light = max(before, light);
      if (loop.light.top > before.top + 0.02 || loop.light.bottom > before.bottom + 0.02) {
        postMessage({ type: "light", key: m.key, light: loop.light });
      }
      break;
    }
    case "dropLoop":
      if (loop?.key === m.key) loop = null;
      break;
    case "settle": {
      if (!loop || loop.key !== m.key || kept?.key !== m.key) {
        postMessage({ type: "done", seq: m.seq, key: m.key, light: null });
        break;
      }
      const { frames, light } = loop;
      loop = null;
      const sigs = frames.map((src) => signatureOf(src, framing(src, m.geo).rect));
      const pick = medoid(sigs);
      const distance = pick === 0 ? 0 : sigDistance(sigs[pick], sigs[0]);
      if (distance > SETTLE_DISTANCE) {
        kept = { key: m.key, src: frames[pick] };
        paint(m, kept.src, light, distance);
      } else {
        postMessage({ type: "done", seq: m.seq, key: m.key, light, distance });
      }
      break;
    }
  }
};
