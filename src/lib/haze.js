/* =====================================================================
   THE HAZE — shared constants, colour math, source analysis & GPU prep

   Pure functions shared by haze.worker.js, haze-gl.js, Ambient.svelte,
   covertone.svelte.js, and tests. All calibrated GPU shader constants live
   in TUNING so JS prep and WebGL2 shaders stay in lockstep.
   ===================================================================== */

/** Linear (WCAG relative) luminance ceilings after dithering. */
export const CEILING = { peak: 0.1, mean: 0.045 };
/** Panel-closed glow scale. */
export const RESTRAINED = 0.5;
/** Long side of the downscaled source readback in pixels. */
export const PROBE = 360;

/* sRGB transfer function and Rec. 709 luminance weights. */
const SRGB_CUT = 0.04045;
const SRGB_SLOPE = 12.92;
const SRGB_OFFSET = 0.055;
const SRGB_GAMMA = 2.4;
const SRGB_LINEAR_CUT = 0.0031308;
const LUMA_R = 0.2126, LUMA_G = 0.7152, LUMA_B = 0.0722;

const EPS3 = 1e-3, EPS4 = 1e-4, EPS5 = 1e-5, EPS6 = 1e-6;

const lin = (c) => (c <= SRGB_CUT ? c / SRGB_SLOPE : ((c + SRGB_OFFSET) / (1 + SRGB_OFFSET)) ** SRGB_GAMMA);
const enc = (y) => (y <= SRGB_LINEAR_CUT ? y * SRGB_SLOPE : (1 + SRGB_OFFSET) * y ** (1 / SRGB_GAMMA) - SRGB_OFFSET);
const clamp01 = (v) => Math.min(1, Math.max(0, v));

/** Relative luminance of an encoded sRGB triple (0..1). */
export function luminance(r, g, b) {
  return LUMA_R * lin(r) + LUMA_G * lin(g) + LUMA_B * lin(b);
}

const LIN8 = new Float32Array(256);
for (let i = 0; i < 256; i++) LIN8[i] = lin(i / 255);
const lum8 = (d, i) => LUMA_R * LIN8[d[i]] + LUMA_G * LIN8[d[i + 1]] + LUMA_B * LIN8[d[i + 2]];

/** `#rrggbb` → encoded [r, g, b] in 0..1. */
export function rgbOf(hex) {
  const n = parseInt(String(hex).replace("#", ""), 16);
  if (!Number.isFinite(n)) return [1, 1, 1];
  return [((n >> 16) & 255) / 255, ((n >> 8) & 255) / 255, (n & 255) / 255];
}

/* --- Oklab (Björn Ottosson's matrices, by rows) ----------------------- */

const LMS_OF_RGB = [0.4122214708, 0.5363325363, 0.0514459929, 0.2119034982, 0.6806995451, 0.1073969566, 0.0883024619, 0.2817188376, 0.6299787005];
const LAB_OF_LMS = [0.2104542553, 0.793617785, -0.0040720468, 1.9779984951, -2.428592205, 0.4505937099, 0.0259040371, 0.7827717662, -0.808675766];
const LMS_OF_LAB = [1, 0.3963377774, 0.2158037573, 1, -0.1055613458, -0.0638541728, 1, -0.0894841775, -1.291485548];
const RGB_OF_LMS = [4.0767416621, -3.3077115913, 0.2309699292, -1.2684380046, 2.6097574011, -0.3413193965, -0.0041960863, -0.7034186147, 1.707614701];
const [M00, M01, M02, M10, M11, M12, M20, M21, M22] = LMS_OF_RGB;
const [N00, N01, N02, N10, N11, N12, N20, N21, N22] = LAB_OF_LMS;
const [, P01, P02, , P11, P12, , P21, P22] = LMS_OF_LAB;
const [Q00, Q01, Q02, Q10, Q11, Q12, Q20, Q21, Q22] = RGB_OF_LMS;

function labOfLinear(lr, lg, lb, o) {
  const l = Math.cbrt(M00 * lr + M01 * lg + M02 * lb);
  const m = Math.cbrt(M10 * lr + M11 * lg + M12 * lb);
  const s = Math.cbrt(M20 * lr + M21 * lg + M22 * lb);
  o[0] = N00 * l + N01 * m + N02 * s;
  o[1] = N10 * l + N11 * m + N12 * s;
  o[2] = N20 * l + N21 * m + N22 * s;
  return o;
}

function linearOfLab(L, A, B, o) {
  const l0 = L + P01 * A + P02 * B;
  const m0 = L + P11 * A + P12 * B;
  const s0 = L + P21 * A + P22 * B;
  const l = l0 * l0 * l0, m = m0 * m0 * m0, s = s0 * s0 * s0;
  o[0] = Q00 * l + Q01 * m + Q02 * s;
  o[1] = Q10 * l + Q11 * m + Q12 * s;
  o[2] = Q20 * l + Q21 * m + Q22 * s;
  return o;
}

/** Encoded sRGB (0..1) → Oklab [L, a, b]. */
export function toOklab(r, g, b) {
  return labOfLinear(lin(r), lin(g), lin(b), [0, 0, 0]);
}

/** Oklab → encoded sRGB (0..1), clamped. */
export function fromOklab(L, A, B) {
  const [r, g, b] = linearOfLab(L, A, B, [0, 0, 0]);
  return [enc(clamp01(r)), enc(clamp01(g)), enc(clamp01(b))];
}

/* --- The fold (vacates burnt-orange..olive mud arc) -------------------- */

const ARC_LO = 38;
const ARC_HI = 156;
const WARM_TIP = 54;
const GREEN_TOE = 138;
const FOLD = (ARC_LO + ARC_HI) / 2;

const degrees360 = (a) => a - 360 * Math.floor(a / 360);

/** Fold hues in [ARC_LO, ARC_HI] onto warm flank (burnt sienna) or green flank (pine). */
export function warpHue(hue, fold = FOLD) {
  const h = degrees360(hue);
  if (h < ARC_LO || h > ARC_HI) return h;
  if (h < fold) return ARC_LO + ((h - ARC_LO) / (fold - ARC_LO)) * (WARM_TIP - ARC_LO);
  return GREEN_TOE + ((h - fold) / (ARC_HI - fold)) * (ARC_HI - GREEN_TOE);
}

/** Ramp 0..1 along the warm flank [ARC_LO, WARM_TIP] for clay lift/soften. */
export function clayOf(h) {
  return h > WARM_TIP ? 0 : Math.max(0, (h - ARC_LO) / (WARM_TIP - ARC_LO));
}

/* --- GPU shader tuning constants -------------------------------------- */

const C_GREY = 0.04;
const GREY_L = 0.5;
const GREY_FLOOR = 0.3;
const TINT_CMAX = 0.12;
const CLAY_SOFTEN = 0.22;
const CLAY_LIFT = 0.04;
const WARM_PALE = 0.05;
const WARM_RICH = 0.13;
const WARM_BREATH = 0.018;
const WARM_KEEP = 0.68;
const WARM_FROM = 22;
const WARM_IN = 14;
const WARM_TO = 64;
const WARM_OUT = 6;
const HAZE_FOLD = 125;
const DITHER_ROOM = 0.97;

const G_SHADOW = 0.13;
const G_MID = 0.3;
const G_LIGHT = 0.58;
const G_HI_GAMMA = 1.3;
const G_CHROMA = 1.56;
const G_CMAX = 0.2;
const L_FLOOR = 0.05;
const G_VIBRANCE = 0.76;
const VIB_KNEE = 0.12;
const C_MEAN = 0.076;
const C_BUDGET_EXP = 0.9;
const P_PEAK = 0.62;
const P_MEAN = 0.33;
const CAP_KEEP = 0.6;
const GAMUT_TOL = 1e-4;
const GAMUT_STEP = 0.88;
const Y_MARGIN = 0.995;
const CAP_ITER = 16;
const LOCAL_SIGMA = 0.05;
const LOCAL_GAIN = 0.82;
const DETAIL_FLOOR = 0.03;
const DETAIL_KMIN = 0.6;
const DETAIL_KMAX = 1.4;

const HK_C = 0.2;
const HK_BLUE = 0.2;
const HK_HUE = 4.8;
const HK_A = Math.cos(HK_HUE), HK_B = Math.sin(HK_HUE);

const LENS = 6;
const UNDER_COVER = 3;
const BLOOM_MIX = 0.09;
const BLOOM_RADIUS = 22;
const CORNER = 18;
const ZOOM = 2.4;
const ZOOM_REACH = 0.55;
const FALLOFF = 0.2;
const FALL_EXP = 1.2;
const FALL_CHROMA = 0.6;
const POOL = 0.2;
const POOL_EXP = 1.3;
const POOL_Y = 0.44;
const POOL_REACH = 0.6;
const GIVE_BACK = 0.85;
const GIVE_MAX = 2.2;
const BAR_X = 0.06;
const BAR_R = 1.05;
const BAR_KNEE = 0.5;
const BAR_TAIL = 0.72;
const SEAM = 44;
const SEAM_IN = 22;
const SEAM_HOLD = 0.5;
const SEAM_REACH = 1.5;
const SEAM_DIM = 0.9;
const SEAM_SOFT = 10;
const GAP = 8;
const SPILL = 16;

/* CSS saturate() luminance-weighted colour matrix weights. */
const SAT_R = 0.213, SAT_G = 0.715, SAT_B = 0.072;

/* Deterministic lowbias32 hash for dither keys shared with GPU shaders. */
const HASH_M1 = 0x7feb352d;
const HASH_M2 = 0x846ca68b;
const NOISE_BITS = 24;
function hash32(v) {
  v ^= v >>> 16;
  v = Math.imul(v, HASH_M1);
  v ^= v >>> 15;
  v = Math.imul(v, HASH_M2);
  v ^= v >>> 16;
  return v >>> 0;
}
export const noiseKeys = (seed) => [hash32(2 * seed), hash32(2 * seed + 1)];

/** Calibrated constants injected into haze-gl.js shaders as #defines. */
export const TUNING = {
  floats: {
    SRGB_CUT, SRGB_SLOPE, SRGB_OFFSET, SRGB_GAMMA, SRGB_LINEAR_CUT, LUMA_R, LUMA_G, LUMA_B,
    EPS3, EPS4, EPS5, EPS6,
    ARC_LO, ARC_HI, WARM_TIP, GREEN_TOE, HAZE_FOLD,
    C_GREY, GREY_L, GREY_FLOOR, TINT_CMAX, CLAY_SOFTEN, CLAY_LIFT,
    WARM_PALE, WARM_RICH, WARM_BREATH, WARM_KEEP, WARM_FROM, WARM_IN, WARM_TO, WARM_OUT,
    G_SHADOW, G_LIGHT, G_HI_GAMMA, G_CHROMA, G_CMAX, L_FLOOR, G_VIBRANCE, VIB_KNEE,
    C_MEAN, C_BUDGET_EXP, P_PEAK, P_MEAN, CAP_KEEP, GAMUT_TOL, GAMUT_STEP, Y_MARGIN,
    LOCAL_GAIN, DETAIL_FLOOR, DETAIL_KMIN, DETAIL_KMAX,
    HK_C, HK_BLUE, HK_A, HK_B,
    BLOOM_MIX,
    FALL_CHROMA, POOL, POOL_EXP, POOL_REACH, GIVE_BACK, GIVE_MAX, BAR_KNEE, BAR_TAIL,
    SEAM, SEAM_IN, SEAM_HOLD, SEAM_DIM, GAP, SPILL,
    MEAN: CEILING.mean,
    NOISE_SCALE: 2 ** NOISE_BITS,
  },
  ints: { CAP_ITER, NOISE_SHIFT: 32 - NOISE_BITS },
  uints: { HASH_M1, HASH_M2 },
  mat3: { LMS_OF_RGB, LAB_OF_LMS, LMS_OF_LAB, RGB_OF_LMS },
};

const smooth = (t) => (t <= 0 ? 0 : t >= 1 ? 1 : t * t * (3 - 2 * t));

function exposureOf(p05, p50, p97) {
  return {
    lo: Math.min(p05, p50 - 0.1),
    mid: p50,
    hi: Math.max(p97 + 0.02, p50 + 0.15),
    M: G_MID - 0.05 * smooth((0.3 - p50) / 0.25),
  };
}

/* --- Reading the source ------------------------------------------------ */

/** Trim near-black letterbox/pillarbox borders up to 40% per side. */
export function cropBorders(data, w, h, rect = [0, 0, w, h]) {
  const BLACK = 20;
  const dark = (x, y) => {
    const i = (y * w + x) * 4;
    return data[i] < BLACK && data[i + 1] < BLACK && data[i + 2] < BLACK;
  };
  let [x0, y0, x1, y1] = rect;
  const rw = x1 - x0, rh = y1 - y0;
  const row = (y) => { for (let x = x0; x < x1; x++) if (!dark(x, y)) return false; return true; };
  const col = (x) => { for (let y = y0; y < y1; y++) if (!dark(x, y)) return false; return true; };
  while (y0 < rect[1] + rh * 0.4 && row(y0)) y0++;
  while (y1 > rect[3] - rh * 0.4 && row(y1 - 1)) y1--;
  while (x0 < rect[0] + rw * 0.4 && col(x0)) x0++;
  while (x1 > rect[2] - rw * 0.4 && col(x1 - 1)) x1--;
  return [x0, y0, x1, y1];
}

/** Part of the source framed like `object-fit: cover` (`shown`) and cropped (`rect`). */
export function framing(src, geo) {
  const { w, h } = src;
  const frame = frameOf(geo);
  const ratio = frame ? frame.w / frame.h : null;
  let shown = [0, 0, w, h];
  if (ratio) {
    if (w / h > ratio) {
      const cw = Math.max(1, Math.round(h * ratio));
      const x0 = Math.floor((w - cw) / 2);
      shown = [x0, 0, x0 + cw, h];
    } else {
      const ch = Math.max(1, Math.round(w / ratio));
      const y0 = Math.floor((h - ch) / 2);
      shown = [0, y0, w, y0 + ch];
    }
  }
  return { shown, rect: cropBorders(src.data, w, h, shown) };
}

/** True for an all-black frame (e.g. a Canvas fading up from black). */
export function isBlank(src) {
  const d = src.data;
  for (let i = 0; i < d.length; i += 4) if (lum8(d, i) > 0.012) return false;
  return true;
}

const STAT_STEP = 2;
const STAT_BINS = 4096;

function sourceStats(src, rect) {
  const [x0, y0, x1, y1] = rect;
  const d = src.data;
  const hist = new Uint32Array(STAT_BINS);
  const lab = [0, 0, 0];
  const greyC2 = (C_GREY * 0.5) ** 2;
  let n = 0, greys = 0;
  for (let y = y0; y < y1; y += STAT_STEP) {
    for (let x = x0; x < x1; x += STAT_STEP) {
      const i = (y * src.w + x) * 4;
      labOfLinear(LIN8[d[i]], LIN8[d[i + 1]], LIN8[d[i + 2]], lab);
      hist[Math.min(STAT_BINS - 1, Math.max(0, (lab[0] * STAT_BINS) | 0))]++;
      if (lab[1] * lab[1] + lab[2] * lab[2] < greyC2) greys++;
      n++;
    }
  }
  const q = (f) => {
    const rank = Math.min(n - 1, Math.floor(f * n));
    let below = 0;
    for (let b = 0; b < STAT_BINS; b++) {
      if (below + hist[b] > rank) return (b + (rank - below + 0.5) / hist[b]) / STAT_BINS;
      below += hist[b];
    }
    return 1;
  };
  return { ex: exposureOf(q(0.05), q(0.5), q(0.97)), grey: greys / Math.max(1, n) };
}

const TOP_END = 0.18;
const BOTTOM_START = 0.58;

/** Columns of the frost sampled for the rail glass tone. */
export const TONE_COLUMNS = [0.07, 0.17];

/** Mean RGB [r, g, b] of sampled RGBA frost bytes. */
export function toneOf(samples) {
  let r = 0, g = 0, b = 0;
  for (let i = 0; i < samples.length; i += 4) {
    r += samples[i];
    g += samples[i + 1];
    b += samples[i + 2];
  }
  const n = Math.max(1, samples.length / 4);
  return [Math.round(r / n), Math.round(g / n), Math.round(b / n)];
}

/** 90th-percentile relative luminance of top/bottom type bands in `shown`. */
export function lightOf(src, shown, bottomUp = false) {
  const [x0, y0, x1, y1] = shown;
  const rows = y1 - y0;
  const topEnd = y0 + Math.max(1, Math.round(rows * TOP_END));
  const lowStart = y0 + Math.round(rows * BOTTOM_START);
  const band = (from, to) => {
    const out = new Float32Array((to - from) * (x1 - x0));
    let n = 0;
    for (let y = from; y < to; y++) {
      const row = (bottomUp ? src.h - 1 - y : y) * src.w;
      for (let x = x0; x < x1; x++) out[n++] = lum8(src.data, (row + x) * 4);
    }
    return out.length ? round3(select(out, Math.min(out.length - 1, Math.floor(out.length * 0.9)))) : 0;
  };
  return { top: band(y0, topEnd), bottom: band(lowStart, y1) };
}

function select(a, k) {
  let lo = 0, hi = a.length - 1;
  while (lo < hi) {
    const pivot = a[(lo + hi) >> 1];
    let i = lo, j = hi;
    while (i <= j) {
      while (a[i] < pivot) i++;
      while (a[j] > pivot) j--;
      if (i <= j) {
        const t = a[i]; a[i] = a[j]; a[j] = t;
        i++;
        j--;
      }
    }
    if (k <= j) hi = j;
    else if (k >= i) lo = i;
    else break;
  }
  return a[k];
}

const round3 = (v) => Math.round(v * 1000) / 1000;

/* --- Loop representative frame ----------------------------------------- */

const SIG = { x: 3, y: 5 };

/** Coarse 3×5 mean Oklab colour grid for frame similarity. */
export function signatureOf(src, rect) {
  const [x0, y0, x1, y1] = rect;
  const out = new Float32Array(SIG.x * SIG.y * 3);
  const lab = [0, 0, 0];
  for (let gy = 0; gy < SIG.y; gy++) {
    for (let gx = 0; gx < SIG.x; gx++) {
      const xa = Math.floor(x0 + ((x1 - x0) * gx) / SIG.x), xb = Math.max(xa + 1, Math.floor(x0 + ((x1 - x0) * (gx + 1)) / SIG.x));
      const ya = Math.floor(y0 + ((y1 - y0) * gy) / SIG.y), yb = Math.max(ya + 1, Math.floor(y0 + ((y1 - y0) * (gy + 1)) / SIG.y));
      let r = 0, g = 0, b = 0, n = 0;
      for (let y = ya; y < yb; y++) {
        for (let x = xa; x < xb; x++) {
          const i = (y * src.w + x) * 4;
          r += LIN8[src.data[i]]; g += LIN8[src.data[i + 1]]; b += LIN8[src.data[i + 2]]; n++;
        }
      }
      labOfLinear(r / n, g / n, b / n, lab);
      out.set(lab, (gy * SIG.x + gx) * 3);
    }
  }
  return out;
}

/** Mean Oklab distance between two signatures. */
export function sigDistance(a, b) {
  let sum = 0;
  for (let i = 0; i < a.length; i += 3) sum += Math.hypot(a[i] - b[i], a[i + 1] - b[i + 1], a[i + 2] - b[i + 2]);
  return sum / (a.length / 3);
}

/** Index of the signature closest to all others. */
export function medoid(sigs) {
  let best = 0, bestSum = Infinity;
  for (let i = 0; i < sigs.length; i++) {
    let sum = 0;
    for (let j = 0; j < sigs.length; j++) if (i !== j) sum += sigDistance(sigs[i], sigs[j]);
    if (sum < bestSum) { bestSum = sum; best = i; }
  }
  return best;
}

export const SETTLE_DISTANCE = 0.08;

/* --- GPU pipeline prep ------------------------------------------------- */

/** Box radius whose three passes each way approximate Gaussian σ. */
export const radiusOf = (sigma) => Math.max(1, Math.round(sigma - 0.5));

function frameOf(geo) {
  if (geo.left == null) return null;
  if (geo.video) return geo.video;
  const x = geo.left * geo.w;
  return { x, y: 0, w: geo.w - x, h: geo.h };
}

/** Per-column [u, scale, falloffL, falloffC] table left of the picture. */
function columnsOf(frame, w) {
  const cols = new Float32Array(w * 4);
  const reach = ZOOM_REACH * Math.max(1, frame.x);
  let u = 0, prev = 0;
  for (let x = w - 1; x >= 0; x--) {
    const d = frame.x - (x + 0.5);
    const o = x * 4;
    if (d <= 0) {
      cols[o] = -d / frame.w;
      cols[o + 1] = cols[o + 2] = cols[o + 3] = 1;
      continue;
    }
    u += (d - prev) / (frame.w * (1 + (ZOOM - 1) * smooth((d + prev) / 2 / reach)));
    prev = d;
    cols[o] = u;
    cols[o + 1] = 1 + (ZOOM - 1) * smooth(d / reach);
    cols[o + 2] = 1 - FALLOFF * (d / Math.max(1, frame.x)) ** FALL_EXP;
    cols[o + 3] = cols[o + 2] ** FALL_CHROMA;
  }
  return cols;
}

function poolOf(frame) {
  const cy = frame.y + frame.h * POOL_Y;
  return { cy, span: Math.max(1, cy - frame.y, frame.y + frame.h - cy) };
}

/** Compute geometry, exposure stats, column LUT, and seam parameters for GPU passes. */
export function prepare(src, geo, tint, scale = 1) {
  const { w, h } = geo;
  const px = geo.px ?? 5;
  const frame = frameOf(geo);
  const immersive = Boolean(geo.immersive);
  const video = frame && geo.video && immersive ? frame : null;
  const cover = Boolean(frame) && !immersive;
  const { shown, rect } = framing(src, geo);
  const rw = rect[2] - rect[0], rh = rect[3] - rect[1];
  const { ex, grey } = sourceStats(src, rect);
  const lens = LENS / px;
  const k = Math.max(w / rw, h / rh);
  let seam = null;
  if (video) {
    const soft = SEAM_SOFT / ((frame.w * px) / rw);
    seam = {
      x0: Math.max(0, Math.floor(frame.x - SEAM / px)),
      x1: Math.min(w, Math.ceil(frame.x + (SEAM_REACH * SEAM_IN) / px)),
      soft,
      ew: Math.min(rw, Math.ceil(((SEAM + SEAM_REACH * SEAM_IN) / px / frame.w) * rw + 3 * soft) + 2),
    };
  }
  return {
    w, h, px, frame, video, cover, immersive, shown, rect, rw, rh, ex, grey, seam,
    tintLab: toOklab(...tint),
    scale,
    s3: Math.cbrt(scale),
    ycap: CEILING.peak * scale * DITHER_ROOM,
    local: LOCAL_SIGMA * Math.max(rw, rh),
    lens,
    softer: lens * UNDER_COVER,
    bloomRadius: BLOOM_RADIUS / px,
    softX0: cover ? Math.max(0, Math.floor(frame.x - 3 * lens * UNDER_COVER)) : 0,
    corner: CORNER / px,
    measureTo: frame && immersive ? Math.max(1, Math.floor(frame.x)) : w,
    cols: frame ? columnsOf(frame, w) : null,
    pool: cover ? poolOf(frame) : null,
    closed: frame ? null : { k, ox: (w - rw * k) / 2, oy: (h - rh * k) / 2, cx: w * BAR_X, radius: w * BAR_R },
  };
}

/* --- Frost & edge token parsing ---------------------------------------- */

/** Parse `--frost-plane` (`blur(...) saturate(...) brightness(...)`) into haze-px params. */
export function parseFrost(value, pxPerHaze) {
  const num = (name) => {
    const m = String(value ?? "").match(new RegExp(name + String.raw`\(\s*([\d.]+)(px|%)?\s*\)`));
    if (!m) return null;
    return m[2] === "%" ? Number(m[1]) / 100 : Number(m[1]);
  };
  const blurPx = num("blur");
  if (!blurPx) return null;
  return { sigma: blurPx / pxPerHaze, saturate: num("saturate") ?? 1, brightness: num("brightness") ?? 1 };
}

/** Parse `--frost-edge` and `--tint-pane` for the GPU gathered-edge pass. */
export function parseEdge(filter, tint) {
  const f = String(filter ?? "");
  const num = (name) => {
    const m = f.match(new RegExp(name + String.raw`\(\s*([\d.]+)(%)?\s*\)`));
    return m ? (m[2] ? Number(m[1]) / 100 : Number(m[1])) : null;
  };
  const gain = num("brightness"), saturate = num("saturate");
  if (gain == null && saturate == null) return null;
  const c = String(tint ?? "").match(/rgba?\(\s*([\d.]+)[\s,]+([\d.]+)[\s,]+([\d.]+)(?:\s*[,/]\s*([\d.]+)(%)?)?\s*\)/);
  const alpha = c && c[4] != null ? (c[5] ? Number(c[4]) / 100 : Number(c[4])) : 0;
  const t = c ? [Number(c[1]) / 255, Number(c[2]) / 255, Number(c[3]) / 255] : [0, 0, 0];
  return { gain: gain ?? 1, saturate: saturate ?? 1, alpha: Math.min(0.95, alpha), tint: t };
}

/** CSS `saturate(s)` colour matrix, by rows. */
export function saturateMatrix(s) {
  return [
    SAT_R + (1 - SAT_R) * s, SAT_G - SAT_G * s, SAT_B - SAT_B * s,
    SAT_R - SAT_R * s, SAT_G + (1 - SAT_G) * s, SAT_B - SAT_B * s,
    SAT_R - SAT_R * s, SAT_G - SAT_G * s, SAT_B + (1 - SAT_B) * s,
  ];
}

/** 4×4 solid RGBA fallback source when a picture cannot be read. */
export function solidSource(rgb) {
  const data = new Uint8ClampedArray(4 * 4 * 4);
  for (let i = 0; i < data.length; i += 4) {
    data[i] = Math.round(rgb[0] * 255);
    data[i + 1] = Math.round(rgb[1] * 255);
    data[i + 2] = Math.round(rgb[2] * 255);
    data[i + 3] = 255;
  }
  return { data, w: 4, h: 4 };
}
