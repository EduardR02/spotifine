/**
 * Baked perimeter edge-gather strips under each glass plane.
 * Draws the frost's gathered twin into 4 CPU canvases per plane (re-drawn only on haze/layout change).
 */

const DEPTH = 12;
const RUN = [[0, 0.86], [1, 0.75], [2, 0.51], [3, 0.31], [4, 0.21], [5, 0.14], [6, 0.085], [7, 0.045], [8, 0.02], [9.5, 0]];
const TURN = [[0, 0], [2.5, 0], [4, 0.02], [5, 0.045], [6, 0.085], [7, 0.14], [8, 0.21], [9, 0.31], [10, 0.51], [11, 0.75], [12, 0.86]];
const FALL_DEG = 168;
const FALL = [[0, 1], [0.38, 0.62], [1, 0.34]];
const SHEEN = { at: [0.14, 0], size: [1.25, 0.92], stops: [[0, 0.078], [0.46, 0.027], [0.7, 0]] };
const CPU = { willReadFrequently: true };

export function holdTwin({ data, w, h }) {
  const copy = new OffscreenCanvas(w, h);
  copy.getContext("2d", CPU).putImageData(new ImageData(data, w, h), 0, 0);
  return copy;
}

function stripsOf(w, h) {
  if (w < 2 * DEPTH || h < 2 * DEPTH) return [];
  return [
    [0, 0, w, DEPTH],
    [0, h - DEPTH, w, DEPTH],
    [0, DEPTH, DEPTH, h - 2 * DEPTH],
    [w - DEPTH, DEPTH, DEPTH, h - 2 * DEPTH],
  ];
}

export function layoutEdges(planes, boxes) {
  planes.length = boxes.length;
  boxes.forEach((box, i) => {
    const old = planes[i];
    const shape = `${box.w},${box.h},${box.r}`;
    if (old?.shape === shape) { old.box = box; return; }
    const strips = stripsOf(box.w, box.h).map((rect, s) => ({
      rect, mask: old?.strips[s]?.mask ?? null, dpr: 0,
    }));
    planes[i] = { box, shape, strips };
  });
}

export function drawStrip(canvas, twin, box, strip, view) {
  const [sx, sy, sw, sh] = strip.rect;
  const W = Math.max(1, Math.round(sw * view.dpr)), H = Math.max(1, Math.round(sh * view.dpr));
  if (canvas.width !== W) canvas.width = W;
  if (canvas.height !== H) canvas.height = H;
  const ctx = canvas.getContext("2d", CPU);
  const kx = W / sw, ky = H / sh;
  const local = (c) => c.setTransform(kx, 0, 0, ky, -sx * kx, -sy * ky);

  local(ctx);
  ctx.globalCompositeOperation = "copy";
  const k = view.slide ? view.slide.stretch : 1;
  const x0 = view.slide ? view.slide.edge - view.slide.from * k : 0;
  ctx.drawImage(twin, x0 - box.x, -box.y, view.w * k, view.h);

  ctx.globalCompositeOperation = "lighter";
  const rx = SHEEN.size[0] * box.w, ry = SHEEN.size[1] * box.h, cx = SHEEN.at[0] * box.w, cy = SHEEN.at[1] * box.h;
  ctx.translate(cx, cy);
  ctx.scale(1, ry / rx);
  const sheen = ctx.createRadialGradient(0, 0, 0, 0, 0, rx);
  for (const [at, a] of SHEEN.stops) sheen.addColorStop(at, `rgb(255 255 255 / ${a})`);
  ctx.fillStyle = sheen;
  ctx.fillRect(sx - cx, (sy - cy) * (rx / ry), sw, sh * (rx / ry));

  if (strip.dpr !== view.dpr) {
    const mask = strip.mask ??= new OffscreenCanvas(W, H);
    if (mask.width !== W) mask.width = W;
    if (mask.height !== H) mask.height = H;
    paintMask(mask, box, strip.rect, view.dpr, local);
    strip.dpr = view.dpr;
  }
  ctx.setTransform(1, 0, 0, 1, 0, 0);
  ctx.globalCompositeOperation = "destination-in";
  ctx.drawImage(strip.mask, 0, 0, W, H, 0, 0, W, H);
  ctx.globalCompositeOperation = "source-over";
}

function paintMask(mask, box, [sx, sy, sw, sh], dpr, local) {
  const m = mask.getContext("2d", CPU);
  m.setTransform(1, 0, 0, 1, 0, 0);
  m.globalCompositeOperation = "source-over";
  m.clearRect(0, 0, mask.width, mask.height);
  local(m);
  m.save();
  m.beginPath();
  m.roundRect(0, 0, box.w, box.h, box.r);
  m.clip();
  const run = (x0, y0, x1, y1) => {
    const g = m.createLinearGradient(x0, y0, x1, y1);
    for (const [at, a] of RUN) g.addColorStop(at / 9.5, `rgb(0 0 0 / ${a})`);
    return g;
  };
  const d = DEPTH, w = box.w, h = box.h, b = 9.5;
  const yb = Math.round((h - b) * dpr) / dpr, xb = Math.round((w - b) * dpr) / dpr;
  const meets = (x, y, pw, ph) => x < sx + sw && x + pw > sx && y < sy + sh && y + ph > sy;
  const piece = (style, x, y, pw, ph) => {
    if (!meets(x, y, pw, ph)) return;
    m.fillStyle = style();
    m.fillRect(x, y, pw, ph);
  };
  piece(() => run(0, 0, 0, b), d, 0, w - 2 * d, b);
  piece(() => run(0, yb + b, 0, yb), d, yb, w - 2 * d, h - yb);
  piece(() => run(0, 0, b, 0), 0, d, b, h - 2 * d);
  piece(() => run(xb + b, 0, xb, 0), xb, d, w - xb, h - 2 * d);
  for (const [cx2, cy2, qx, qy] of [[d, d, 0, 0], [w - d, d, w - d, 0], [d, h - d, 0, h - d], [w - d, h - d, w - d, h - d]]) {
    piece(() => {
      const g = m.createRadialGradient(cx2, cy2, 0, cx2, cy2, d);
      for (const [at, a] of TURN) g.addColorStop(at / d, `rgb(0 0 0 / ${a})`);
      return g;
    }, qx, qy, d, d);
  }
  m.restore();
  const rad = (FALL_DEG * Math.PI) / 180;
  const dx = Math.sin(rad), dy = -Math.cos(rad);
  const half = (Math.abs(w * dx) + Math.abs(h * dy)) / 2;
  const fall = m.createLinearGradient(w / 2 - dx * half, h / 2 - dy * half, w / 2 + dx * half, h / 2 + dy * half);
  for (const [at, a] of FALL) fall.addColorStop(at, `rgb(0 0 0 / ${a})`);
  m.globalCompositeOperation = "destination-in";
  m.fillStyle = fall;
  m.fillRect(sx, sy, sw, sh);
}
