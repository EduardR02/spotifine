/* =====================================================================
   CONTENT COLOUR — dominant hue extraction & safe dark palettes
   ===================================================================== */

import { coverUrl } from "./state.svelte.js";
import { boundedReads } from "./cover-work.js";
import { toOklab, fromOklab, warpHue, clayOf } from "./haze.js";

/** Oklch → `#rrggbb`, gamut-clipped per channel. */
function hex(L, C, hueDeg) {
  const h = (hueDeg * Math.PI) / 180;
  const [r, g, b] = fromOklab(L, C * Math.cos(h), C * Math.sin(h)).map((v) => Math.round(v * 255));
  return `#${((1 << 24) | (r << 16) | (g << 8) | b).toString(16).slice(1)}`;
}

/** Build fixed-lightness dark palette from hue + chroma, warping out of the mud arc. */
function palette(hue, chroma) {
  const c = Math.min(0.115, Math.max(0, chroma));
  const h = warpHue(hue);
  const clay = clayOf(h);
  const lift = 0.06 * clay;
  const cw = c * (1 - 0.22 * clay);
  return {
    hue: h,
    chroma: c,
    wash: hex(0.35 + lift, cw, h),
    washDeep: hex(0.26 + lift, cw * 0.82, h),
    glow: hex(0.6, Math.min(0.14, c * 1.25), h),
    mark: hex(0.79, Math.min(0.145, Math.max(0.065, c * 1.35)), h),
    tileA: hex(0.68, Math.min(0.14, c * 1.3), h),
    tileB: hex(0.32, Math.min(0.1, c * 0.9), h),
  };
}

/** Fixed-point identity hues outside the warp arc for coverless entities. */
const IDENTITY_HUES = [14, 38, 158, 172, 198, 228, 268, 316];

function fnv(seed) {
  let h = 0x811c9dc5;
  for (let i = 0; i < seed.length; i++) {
    h ^= seed.charCodeAt(i);
    h = Math.imul(h, 0x01000193) >>> 0;
  }
  return h;
}

export const paletteFor = palette;

export function identityTone(seed, chroma = 0.095) {
  return palette(IDENTITY_HUES[fnv(String(seed ?? "")) % IDENTITY_HUES.length], chroma);
}

/* --- Extraction ------------------------------------------------------ */

const SAMPLE = 16;
const BUCKETS = 24;
const MIN_ALPHA = 200;
const MIN_L = 0.16;
const MAX_L = 0.93;
const MIN_C = 0.035;

let canvas = null;
function scratch() {
  if (!canvas) {
    canvas = document.createElement("canvas");
    canvas.width = SAMPLE;
    canvas.height = SAMPLE;
  }
  return canvas;
}

/** Sample dominant hue on an off-DOM CORS image so a CORS failure never breaks visible art. */
function readHue(url) {
  return new Promise((resolve, reject) => {
    const img = new Image();
    img.crossOrigin = "anonymous";
    img.decoding = "async";
    img.onerror = reject;
    img.onload = () => {
      try {
        const c = scratch();
        const ctx = c.getContext("2d", { willReadFrequently: true });
        if (!ctx) return reject(new Error("No sampling canvas"));
        ctx.clearRect(0, 0, SAMPLE, SAMPLE);
        ctx.drawImage(img, 0, 0, SAMPLE, SAMPLE);
        const { data } = ctx.getImageData(0, 0, SAMPLE, SAMPLE);

        const sumA = new Float64Array(BUCKETS);
        const sumB = new Float64Array(BUCKETS);
        const weight = new Float64Array(BUCKETS);
        let best = -1;
        let bestWeight = 0;

        for (let i = 0; i < data.length; i += 4) {
          if (data[i + 3] < MIN_ALPHA) continue;
          const [L, a, b] = toOklab(data[i] / 255, data[i + 1] / 255, data[i + 2] / 255);
          if (L < MIN_L || L > MAX_L) continue;
          const C = Math.hypot(a, b);
          if (C < MIN_C) continue;
          const w = (C - MIN_C) * (1 - Math.min(1, Math.abs(L - 0.55) / 0.55) * 0.7);
          let angle = (Math.atan2(b, a) * 180) / Math.PI;
          if (angle < 0) angle += 360;
          const k = Math.floor(angle / (360 / BUCKETS)) % BUCKETS;
          sumA[k] += a * w;
          sumB[k] += b * w;
          weight[k] += w;
        }

        for (let k = 0; k < BUCKETS; k++) {
          const total =
            weight[k] +
            weight[(k + 1) % BUCKETS] * 0.5 +
            weight[(k + BUCKETS - 1) % BUCKETS] * 0.5;
          if (total > bestWeight) {
            bestWeight = total;
            best = k;
          }
        }
        if (best < 0 || bestWeight <= 0) return resolve("mono");

        const a = sumA[best];
        const b = sumB[best];
        let angle = (Math.atan2(b, a) * 180) / Math.PI;
        if (angle < 0) angle += 360;
        const agreement = Math.min(1, bestWeight / (SAMPLE * SAMPLE * 0.03));
        resolve({ hue: angle, chroma: 0.028 + 0.087 * agreement });
      } catch (error) {
        reject(error);
      }
    };
    img.src = url;
  });
}

const readHueOnce = boundedReads((local) => readHue(local), { max: 256, limit: 4 });

/* --- Store ----------------------------------------------------------- */

const tones = $state({});
const inflight = new Set();
const TONE_CACHE_MAX = 512;
const toneRecency = new Set();
const warming = new Map();

function touchTone(key) {
  toneRecency.delete(key);
  toneRecency.add(key);
  if (toneRecency.size > TONE_CACHE_MAX) {
    const oldest = toneRecency.values().next().value;
    toneRecency.delete(oldest);
    delete tones[oldest];
  }
}

/** Speculatively sample and cache a coloured cover's palette. */
export function warmCoverTone(url) {
  if (!url || tones[url] || inflight.has(url) || warming.has(url)) return;
  const sample = readHueOnce(url, coverUrl(url, 48));
  warming.set(url, sample);
  sample.then((found) => {
    if (found !== "mono" && !inflight.has(url)) {
      tones[url] = palette(found.hue, found.chroma);
      touchTone(url);
    }
  }, () => {}).finally(() => warming.delete(url));
}

function sampleFor(url) {
  const read = () => readHueOnce(url, coverUrl(url, 48));
  return (warming.get(url)?.catch(read) ?? read()).catch(() => null);
}

/** Match Cover.svelte's visible tile set: 4 distinct covers for a mosaic, else the first. */
function coverPool(covers) {
  const list = Array.isArray(covers) ? covers : [covers];
  const pool = [...new Set(list.filter(Boolean))].slice(0, 4);
  return pool.length >= 4 ? pool : pool.slice(0, 1);
}

/** Synchronous palette lookup; returns identity tone immediately and upgrades reactively. */
export function coverTone(covers, seed = "") {
  const pool = coverPool(covers);
  const key = pool.join("|") || `seed:${seed}`;
  const hit = tones[key];
  if (hit) {
    touchTone(key);
    return hit;
  }

  if (pool.length && !inflight.has(key)) {
    inflight.add(key);
    Promise.all(pool.map(sampleFor))
      .then((found) => {
        let best = null;
        for (const f of found) if (f && f !== "mono" && (!best || f.chroma > best.chroma)) best = f;
        tones[key] = best ? palette(best.hue, best.chroma) : identityTone(seed || key, 0.022);
        touchTone(key);
      })
      .catch(() => {
        tones[key] = identityTone(seed || key);
        touchTone(key);
      })
      .finally(() => inflight.delete(key));
  }
  return identityTone(seed || key);
}

/** Lazy card colour: activates on pointer/focus, or intersection when always-coloured. */
export function cardTone(node, initial) {
  let source = $state(initial);
  let active = $state(false);
  const activate = () => { active = true; };
  node.addEventListener("pointerenter", activate, { once: true });
  node.addEventListener("focusin", activate, { once: true });
  const observer = initial[2] ? new IntersectionObserver(([entry]) => {
    if (!entry.isIntersecting) return;
    activate();
    observer.disconnect();
  }, { rootMargin: "120px" }) : null;
  observer?.observe(node);
  $effect(() => {
    if (!active) return;
    const tone = coverTone(source[0], source[1]);
    node.style.setProperty("--tone-glow", tone.glow);
    node.style.setProperty("--tone-wash", tone.wash);
  });
  return {
    update(value) { source = value; },
    destroy() {
      node.removeEventListener("pointerenter", activate);
      observer?.disconnect();
      node.removeEventListener("focusin", activate);
    },
  };
}
