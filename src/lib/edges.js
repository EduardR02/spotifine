/**
 * Baked perimeter optical bevel strips under each glass plane.
 * Precomputes 1D straight-run profiles + a single shared 12×12 corner quadrant LUT
 * per DPR (< 25 KB), pre-blends 1D row/column texel runs with forward diffs, uses
 * packed Uint32 writes + a 256-entry light-presence LUT, and shares two scratch ImageData buffers.
 */

const DEPTH = 12;
const REFRACT = 28;
const DISPERSION = 1.5;
const TROUGH = 0.28;
const CAUSTIC_WIDTH = 0.28;
const PEAK = 0.88;
const SHARPNESS = 1.05;
const SPECULAR = 0.07;
const FALL_DEG = 158;
const FALL_FLOOR = 0.52;
const FALL_SPAN = 1 - FALL_FLOOR;
const FALL_RAD = (FALL_DEG * Math.PI) / 180;
const FALL_DX = Math.sin(FALL_RAD);
const FALL_DY = -Math.cos(FALL_RAD);
const LIGHT_X = -0.32;
const LIGHT_Y = -0.95;
const CPU = { willReadFrequently: true };

const smoothstep = (t) => (t <= 0 ? 0 : t >= 1 ? 1 : t * t * (3 - 2 * t));

// 256-entry lightPresence lookup indexed by integer luminance (0..255).
const LP_LUT = new Float32Array(256);
for (let i = 0; i < 256; i++) {
  LP_LUT[i] = 0.25 + 0.75 * smoothstep((i / 255) * 2.2);
}

// Reusable 1D pre-blend scratch buffers (resized only if twin dimensions grow).
let lineCap = 0;
let sR = null, sG = null, sB = null;
let dR = null, dG = null, dB = null;

function ensureLineScratch(n) {
  if (n <= lineCap) return;
  lineCap = Math.max(n, 512);
  sR = new Float32Array(lineCap);
  sG = new Float32Array(lineCap);
  sB = new Float32Array(lineCap);
  dR = new Float32Array(lineCap);
  dG = new Float32Array(lineCap);
  dB = new Float32Array(lineCap);
}

// Two shared ImageData scratch buffers (horizontal & vertical) reused across all strips and layers.
let scratchH = null;
let scratchV = null;

function acquireScratch(ctx, isHoriz, W, H) {
  let s = isHoriz ? scratchH : scratchV;
  if (!s || s.w < W || s.h < H) {
    const w = Math.max(W, s ? s.w : 0);
    const h = Math.max(H, s ? s.h : 0);
    const img = ctx.createImageData(w, h);
    s = { img, out32: new Uint32Array(img.data.buffer), w, h };
    if (isHoriz) scratchH = s;
    else scratchV = s;
  }
  return s;
}

export function holdTwin({ data, w, h }) {
  return { data, w, h };
}

function stripsOf(w, h) {
  if (w < 2 * DEPTH || h < 2 * DEPTH) return [];
  return [
    { side: 0, rect: [0, 0, w, DEPTH] },
    { side: 1, rect: [0, h - DEPTH, w, DEPTH] },
    { side: 2, rect: [0, DEPTH, DEPTH, h - 2 * DEPTH] },
    { side: 3, rect: [w - DEPTH, DEPTH, DEPTH, h - 2 * DEPTH] },
  ];
}

export function layoutEdges(planes, boxes) {
  planes.length = boxes.length;
  boxes.forEach((box, i) => {
    const old = planes[i];
    const shape = `${box.w},${box.h},${box.r}`;
    if (old?.shape === shape) { old.box = box; return; }
    planes[i] = { box, shape, strips: stripsOf(box.w, box.h) };
  });
}

function specFor(nx, ny, caustic) {
  const ndl = nx * LIGHT_X + ny * LIGHT_Y;
  if (ndl > 0) return Math.pow(ndl, 1.8) * caustic * SPECULAR * 255;
  if (ndl < 0) return Math.pow(-ndl, 2.2) * caustic * SPECULAR * 0.35 * 255;
  return 0;
}

/** Shared per-(dpr, radius) bevel LUT: 1D straight-run profile + 12×12 corner quadrant. */
const lutCache = new Map();

function getBevelLut(dpr, radius, depthPx) {
  const key = `${dpr}|${radius}|${depthPx}`;
  const hit = lutCache.get(key);
  if (hit) return hit;
  if (lutCache.size >= 8) lutCache.clear();

  const D = Math.min(DEPTH, radius || DEPTH);
  const ky = depthPx / DEPTH;
  const runOffR = new Float32Array(depthPx);
  const runOffG = new Float32Array(depthPx);
  const runOffB = new Float32Array(depthPx);
  const runLift = new Float32Array(depthPx);
  const runAlpha = new Float32Array(depthPx);
  const runSpecT = new Float32Array(depthPx);
  const runSpecB = new Float32Array(depthPx);
  const runSpecL = new Float32Array(depthPx);
  const runSpecR = new Float32Array(depthPx);

  for (let i = 0; i < depthPx; i++) {
    const dist = (i + 0.5) / ky;
    if (dist >= D) continue;
    const aa = smoothstep((dist * ky + 0.6) / 1.2);
    if (aa <= 0) continue;
    const u = dist / D;
    const inv = 1 - u;
    const bend = inv * inv * (1 + 0.35 * u);
    const caustic = Math.exp(-Math.pow(u / CAUSTIC_WIDTH, 1.5));
    const tPhase = (u - 0.22) / 0.56;
    const dark = tPhase > 0 && tPhase < 1 ? 1 - TROUGH * Math.sin(Math.PI * tPhase) : 1;

    runOffR[i] = bend * (REFRACT + DISPERSION);
    runOffG[i] = bend * REFRACT;
    runOffB[i] = bend * (REFRACT - DISPERSION);
    runLift[i] = (0.72 + 0.30 * caustic) * dark;
    runAlpha[i] = aa * PEAK * Math.pow(inv, SHARPNESS) * (0.22 + 0.78 * caustic) * 255;
    runSpecT[i] = specFor(0, -1, caustic);
    runSpecB[i] = specFor(0, 1, caustic);
    runSpecL[i] = specFor(-1, 0, caustic);
    runSpecR[i] = specFor(1, 0, caustic);
  }

  const cW = Math.max(1, Math.round(radius * ky));
  const cH = depthPx;
  const n = cW * cH;
  const cOffRx = new Float32Array(n), cOffRy = new Float32Array(n);
  const cOffGx = new Float32Array(n), cOffGy = new Float32Array(n);
  const cOffBx = new Float32Array(n), cOffBy = new Float32Array(n);
  const cLift = new Float32Array(n), cAlpha = new Float32Array(n);
  const cSpecTL = new Float32Array(n), cSpecTR = new Float32Array(n);
  const cSpecBL = new Float32Array(n), cSpecBR = new Float32Array(n);

  for (let cy = 0; cy < cH; cy++) {
    const ly = (cy + 0.5) / ky;
    const qy = radius - ly;
    for (let cx = 0; cx < cW; cx++) {
      const lx = (cx + 0.5) / ky;
      const qx = radius - lx;
      let dist, nx, ny;
      if (qx > 0 && qy > 0) {
        const len = Math.hypot(qx, qy);
        if (len > 1e-4) { dist = radius - len; nx = -qx / len; ny = -qy / len; }
        else { dist = radius; nx = -0.7071; ny = -0.7071; }
      } else if (qx > qy) {
        dist = radius - qx; nx = -1; ny = 0;
      } else {
        dist = radius - qy; nx = 0; ny = -1;
      }
      if (dist >= D) continue;
      const aa = smoothstep((dist * ky + 0.6) / 1.2);
      if (aa <= 0) continue;

      const u = dist < 0 ? 0 : dist / D;
      const inv = 1 - u;
      const bend = inv * inv * (1 + 0.35 * u);
      const caustic = Math.exp(-Math.pow(u / CAUSTIC_WIDTH, 1.5));
      const tPhase = (u - 0.22) / 0.56;
      const dark = tPhase > 0 && tPhase < 1 ? 1 - TROUGH * Math.sin(Math.PI * tPhase) : 1;

      const idx = cy * cW + cx;
      const oR = bend * (REFRACT + DISPERSION);
      const oG = bend * REFRACT;
      const oB = bend * (REFRACT - DISPERSION);
      cOffRx[idx] = nx * oR; cOffRy[idx] = ny * oR;
      cOffGx[idx] = nx * oG; cOffGy[idx] = ny * oG;
      cOffBx[idx] = nx * oB; cOffBy[idx] = ny * oB;
      cLift[idx] = (0.72 + 0.30 * caustic) * dark;
      cAlpha[idx] = aa * PEAK * Math.pow(inv, SHARPNESS) * (0.22 + 0.78 * caustic) * 255;
      cSpecTL[idx] = specFor(nx, ny, caustic);
      cSpecTR[idx] = specFor(-nx, ny, caustic);
      cSpecBL[idx] = specFor(nx, -ny, caustic);
      cSpecBR[idx] = specFor(-nx, -ny, caustic);
    }
  }

  const lut = {
    runOffR, runOffG, runOffB, runLift, runAlpha, runSpecT, runSpecB, runSpecL, runSpecR,
    cW, cH, cOffRx, cOffRy, cOffGx, cOffGy, cOffBx, cOffBy, cLift, cAlpha,
    cSpecTL, cSpecTR, cSpecBL, cSpecBR,
  };
  lutCache.set(key, lut);
  return lut;
}

function sampleCh(src, tw, th, fx, fy, ch) {
  const cx = fx < 0 ? 0 : fx > tw - 1 ? tw - 1 : fx;
  const cy = fy < 0 ? 0 : fy > th - 1 ? th - 1 : fy;
  const x0 = cx | 0, y0 = cy | 0;
  const x1 = x0 + 1 < tw ? x0 + 1 : x0;
  const y1 = y0 + 1 < th ? y0 + 1 : y0;
  const tx = cx - x0, ty = cy - y0;
  const r0 = y0 * tw, r1 = y1 * tw;
  const i00 = ((r0 + x0) << 2) + ch, i10 = ((r0 + x1) << 2) + ch;
  const i01 = ((r1 + x0) << 2) + ch, i11 = ((r1 + x1) << 2) + ch;
  const top = src[i00] + (src[i10] - src[i00]) * tx;
  const bot = src[i01] + (src[i11] - src[i01]) * tx;
  return top + (bot - top) * ty;
}

export function drawStrip(canvas, twin, box, strip, view) {
  const [sx, sy, sw, sh] = strip.rect;
  const dpr = view.dpr || 1;
  const W = Math.max(1, Math.round(sw * dpr)), H = Math.max(1, Math.round(sh * dpr));
  if (canvas.width !== W) canvas.width = W;
  if (canvas.height !== H) canvas.height = H;
  const ctx = canvas.getContext("2d", CPU);

  const side = strip.side;
  const isHoriz = side < 2;
  const { img, out32, w: stride } = acquireScratch(ctx, isHoriz, W, H);

  const depthPx = isHoriz ? H : W;
  const radius = Math.max(0, Math.min(box.r?.[0] ?? 12, box.w * 0.5, box.h * 0.5));
  const lut = getBevelLut(dpr, radius, depthPx);

  const invKx = sw / W, invKy = sh / H;
  const bw = box.w, bh = box.h;
  const k = view.slide ? view.slide.stretch : 1;
  const x0 = view.slide ? view.slide.edge - view.slide.from * k : 0;
  const tw = twin.w, th = twin.h, src = twin.data;
  const twMax = tw - 1, thMax = th - 1;
  const txScale = tw / (view.w * k);
  const tyScale = th / view.h;
  const fHalf2 = (Math.abs(bw * FALL_DX) + Math.abs(bh * FALL_DY)) || 1;
  const projBase = 0.5 - (bw * 0.5 * FALL_DX + bh * 0.5 * FALL_DY) / fHalf2;
  const projDx = FALL_DX / fHalf2, projDy = FALL_DY / fHalf2;

  ensureLineScratch(isHoriz ? tw : th);

  if (isHoriz) {
    const isBottom = side === 1;
    const ny = isBottom ? 1 : -1;
    const runSpec = isBottom ? lut.runSpecB : lut.runSpecT;
    const cW = Math.min(lut.cW, W >> 1);
    const rightStart = W - cW;
    const fxStart = (box.x + sx + (cW + 0.5) * invKx - x0) * txScale - 0.5;
    const fxStep = invKx * txScale;
    const projStepX = invKx * projDx;

    const fxEnd = fxStart + Math.max(0, rightStart - 1 - cW) * fxStep;
    const xMin = Math.min(twMax, Math.max(0, Math.floor(fxStart)));
    const xMax = Math.min(twMax, Math.max(xMin, Math.floor(fxEnd) + 1));

    for (let iy = 0; iy < H; iy++) {
      const dIdx = isBottom ? H - 1 - iy : iy;
      const ly = sy + (iy + 0.5) * invKy;
      const vyBase = box.y + ly;
      const rowP = iy * stride;
      const rowProj = projBase + ly * projDy;

      const alphaBase = lut.runAlpha[dIdx];
      if (alphaBase >= 0.5 && rightStart > cW) {
        const lift = lut.runLift[dIdx];
        const specBase = runSpec[dIdx];

        let fyR = (vyBase + ny * lut.runOffR[dIdx]) * tyScale - 0.5;
        let fyG = (vyBase + ny * lut.runOffG[dIdx]) * tyScale - 0.5;
        let fyB = (vyBase + ny * lut.runOffB[dIdx]) * tyScale - 0.5;
        if (fyR < 0) fyR = 0; else if (fyR > thMax) fyR = thMax;
        if (fyG < 0) fyG = 0; else if (fyG > thMax) fyG = thMax;
        if (fyB < 0) fyB = 0; else if (fyB > thMax) fyB = thMax;

        const y0R = fyR | 0, y1R = y0R < thMax ? y0R + 1 : y0R, tyR = fyR - y0R, ityR = 1 - tyR;
        const y0G = fyG | 0, y1G = y0G < thMax ? y0G + 1 : y0G, tyG = fyG - y0G, ityG = 1 - tyG;
        const y0B = fyB | 0, y1B = y0B < thMax ? y0B + 1 : y0B, tyB = fyB - y0B, ityB = 1 - tyB;
        const rR0 = y0R * tw, rR1 = y1R * tw;
        const rG0 = y0G * tw, rG1 = y1G * tw;
        const rB0 = y0B * tw, rB1 = y1B * tw;

        for (let x = xMin; x <= xMax; x++) {
          sR[x] = src[(rR0 + x) << 2] * ityR + src[(rR1 + x) << 2] * tyR;
          sG[x] = src[((rG0 + x) << 2) + 1] * ityG + src[((rG1 + x) << 2) + 1] * tyG;
          sB[x] = src[((rB0 + x) << 2) + 2] * ityB + src[((rB1 + x) << 2) + 2] * tyB;
        }
        for (let x = xMin; x < xMax; x++) {
          dR[x] = sR[x + 1] - sR[x];
          dG[x] = sG[x + 1] - sG[x];
          dB[x] = sB[x + 1] - sB[x];
        }
        dR[xMax] = 0;
        dG[xMax] = 0;
        dB[xMax] = 0;

        let fx = fxStart;
        let proj = rowProj + (sx + (cW + 0.5) * invKx) * projDx;

        for (let ix = cW; ix < rightStart; ix++, fx += fxStep, proj += projStepX) {
          const cx = fx < 0 ? 0 : fx > twMax ? twMax : fx;
          const x0i = cx | 0;
          const tx = cx - x0i;

          const r = sR[x0i] + dR[x0i] * tx;
          const g = sG[x0i] + dG[x0i] * tx;
          const b = sB[x0i] + dB[x0i] * tx;

          const lumIdx = (0.2126 * r + 0.7152 * g + 0.0722 * b) | 0;
          const spec = specBase * LP_LUT[lumIdx > 255 ? 255 : lumIdx];

          let rr = (r * lift + spec) | 0;
          let gg = (g * lift + spec) | 0;
          let bb = (b * lift + spec) | 0;
          if (rr > 255) rr = 255;
          if (gg > 255) gg = 255;
          if (bb > 255) bb = 255;

          const pClamped = proj < 0 ? 0 : proj > 1 ? 1 : proj;
          let a = ((1 - FALL_SPAN * pClamped) * alphaBase + 0.5) | 0;
          if (a > 255) a = 255;
          out32[rowP + ix] = (a << 24) | (bb << 16) | (gg << 8) | rr;
        }
      } else if (rightStart > cW) {
        out32.fill(0, rowP + cW, rowP + rightStart);
      }

      const cRow = dIdx * lut.cW;
      const specLeftArr = isBottom ? lut.cSpecBL : lut.cSpecTL;
      const specRightArr = isBottom ? lut.cSpecBR : lut.cSpecTR;
      const sySign = isBottom ? -1 : 1;

      for (let cx = 0; cx < cW; cx++) {
        const idx = cRow + cx;
        const aBase = lut.cAlpha[idx];
        const rx = W - 1 - cx;
        if (aBase < 0.5) {
          out32[rowP + cx] = 0;
          out32[rowP + rx] = 0;
          continue;
        }
        const lift = lut.cLift[idx];

        // Left corner
        {
          const lx = sx + (cx + 0.5) * invKx;
          const vx = box.x + lx;
          const r = sampleCh(src, tw, th, (vx + lut.cOffRx[idx] - x0) * txScale - 0.5, (vyBase + sySign * lut.cOffRy[idx]) * tyScale - 0.5, 0);
          const g = sampleCh(src, tw, th, (vx + lut.cOffGx[idx] - x0) * txScale - 0.5, (vyBase + sySign * lut.cOffGy[idx]) * tyScale - 0.5, 1);
          const b = sampleCh(src, tw, th, (vx + lut.cOffBx[idx] - x0) * txScale - 0.5, (vyBase + sySign * lut.cOffBy[idx]) * tyScale - 0.5, 2);
          const lumIdx = (0.2126 * r + 0.7152 * g + 0.0722 * b) | 0;
          const spec = specLeftArr[idx] * LP_LUT[lumIdx > 255 ? 255 : lumIdx];
          let rr = (r * lift + spec) | 0, gg = (g * lift + spec) | 0, bb = (b * lift + spec) | 0;
          if (rr > 255) rr = 255;
          if (gg > 255) gg = 255;
          if (bb > 255) bb = 255;
          const proj = rowProj + lx * projDx;
          const pClamped = proj < 0 ? 0 : proj > 1 ? 1 : proj;
          let a = ((1 - FALL_SPAN * pClamped) * aBase + 0.5) | 0;
          if (a > 255) a = 255;
          out32[rowP + cx] = (a << 24) | (bb << 16) | (gg << 8) | rr;
        }

        // Right corner
        {
          const lx = sx + (rx + 0.5) * invKx;
          const vx = box.x + lx;
          const r = sampleCh(src, tw, th, (vx - lut.cOffRx[idx] - x0) * txScale - 0.5, (vyBase + sySign * lut.cOffRy[idx]) * tyScale - 0.5, 0);
          const g = sampleCh(src, tw, th, (vx - lut.cOffGx[idx] - x0) * txScale - 0.5, (vyBase + sySign * lut.cOffGy[idx]) * tyScale - 0.5, 1);
          const b = sampleCh(src, tw, th, (vx - lut.cOffBx[idx] - x0) * txScale - 0.5, (vyBase + sySign * lut.cOffBy[idx]) * tyScale - 0.5, 2);
          const lumIdx = (0.2126 * r + 0.7152 * g + 0.0722 * b) | 0;
          const spec = specRightArr[idx] * LP_LUT[lumIdx > 255 ? 255 : lumIdx];
          let rr = (r * lift + spec) | 0, gg = (g * lift + spec) | 0, bb = (b * lift + spec) | 0;
          if (rr > 255) rr = 255;
          if (gg > 255) gg = 255;
          if (bb > 255) bb = 255;
          const proj = rowProj + lx * projDx;
          const pClamped = proj < 0 ? 0 : proj > 1 ? 1 : proj;
          let a = ((1 - FALL_SPAN * pClamped) * aBase + 0.5) | 0;
          if (a > 255) a = 255;
          out32[rowP + rx] = (a << 24) | (bb << 16) | (gg << 8) | rr;
        }
      }
    }
  } else {
    const isRight = side === 3;
    const nx = isRight ? 1 : -1;
    const runSpec = isRight ? lut.runSpecR : lut.runSpecL;
    const fyStart = (box.y + sy + 0.5 * invKy) * tyScale - 0.5;
    const fyStep = invKy * tyScale;
    const projStepY = invKy * projDy;

    const fyEnd = fyStart + Math.max(0, H - 1) * fyStep;
    const yMin = Math.min(thMax, Math.max(0, Math.floor(fyStart)));
    const yMax = Math.min(thMax, Math.max(yMin, Math.floor(fyEnd) + 1));

    for (let ix = 0; ix < W; ix++) {
      const dIdx = isRight ? W - 1 - ix : ix;
      const alphaBase = lut.runAlpha[dIdx];
      if (alphaBase < 0.5) {
        for (let p = ix, end = H * stride; p < end; p += stride) out32[p] = 0;
        continue;
      }

      const lx = sx + (ix + 0.5) * invKx;
      const vxBase = box.x + lx;
      const lift = lut.runLift[dIdx];
      const specBase = runSpec[dIdx];

      let fxR = (vxBase + nx * lut.runOffR[dIdx] - x0) * txScale - 0.5;
      let fxG = (vxBase + nx * lut.runOffG[dIdx] - x0) * txScale - 0.5;
      let fxB = (vxBase + nx * lut.runOffB[dIdx] - x0) * txScale - 0.5;
      if (fxR < 0) fxR = 0; else if (fxR > twMax) fxR = twMax;
      if (fxG < 0) fxG = 0; else if (fxG > twMax) fxG = twMax;
      if (fxB < 0) fxB = 0; else if (fxB > twMax) fxB = twMax;

      const x0R = fxR | 0, x1R = x0R < twMax ? x0R + 1 : x0R, txR = fxR - x0R, itxR = 1 - txR;
      const x0G = fxG | 0, x1G = x0G < twMax ? x0G + 1 : x0G, txG = fxG - x0G, itxG = 1 - txG;
      const x0B = fxB | 0, x1B = x0B < twMax ? x0B + 1 : x0B, txB = fxB - x0B, itxB = 1 - txB;

      for (let y = yMin; y <= yMax; y++) {
        const row = y * tw;
        sR[y] = src[(row + x0R) << 2] * itxR + src[(row + x1R) << 2] * txR;
        sG[y] = src[((row + x0G) << 2) + 1] * itxG + src[((row + x1G) << 2) + 1] * txG;
        sB[y] = src[((row + x0B) << 2) + 2] * itxB + src[((row + x1B) << 2) + 2] * txB;
      }
      for (let y = yMin; y < yMax; y++) {
        dR[y] = sR[y + 1] - sR[y];
        dG[y] = sG[y + 1] - sG[y];
        dB[y] = sB[y + 1] - sB[y];
      }
      dR[yMax] = 0;
      dG[yMax] = 0;
      dB[yMax] = 0;

      let fy = fyStart;
      let proj = projBase + lx * projDx + (sy + 0.5 * invKy) * projDy;
      let p = ix;

      for (let iy = 0; iy < H; iy++, fy += fyStep, proj += projStepY, p += stride) {
        const cy = fy < 0 ? 0 : fy > thMax ? thMax : fy;
        const y0i = cy | 0;
        const ty = cy - y0i;

        const r = sR[y0i] + dR[y0i] * ty;
        const g = sG[y0i] + dG[y0i] * ty;
        const b = sB[y0i] + dB[y0i] * ty;

        const lumIdx = (0.2126 * r + 0.7152 * g + 0.0722 * b) | 0;
        const spec = specBase * LP_LUT[lumIdx > 255 ? 255 : lumIdx];

        let rr = (r * lift + spec) | 0, gg = (g * lift + spec) | 0, bb = (b * lift + spec) | 0;
        if (rr > 255) rr = 255;
        if (gg > 255) gg = 255;
        if (bb > 255) bb = 255;

        const pClamped = proj < 0 ? 0 : proj > 1 ? 1 : proj;
        let a = ((1 - FALL_SPAN * pClamped) * alphaBase + 0.5) | 0;
        if (a > 255) a = 255;
        out32[p] = (a << 24) | (bb << 16) | (gg << 8) | rr;
      }
    }
  }

  ctx.putImageData(img, 0, 0, 0, 0, W, H);
}
