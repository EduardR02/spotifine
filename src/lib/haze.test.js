import { expect, test } from "bun:test";
import {
  cropBorders,
  lightOf,
  framing,
  prepare,
  signatureOf,
  sigDistance,
  medoid,
  isBlank,
  solidSource,
  luminance,
  toOklab,
  fromOklab,
  warpHue,
  clayOf,
  parseFrost,
  parseEdge,
  toneOf,
  CEILING,
  RESTRAINED,
  SETTLE_DISTANCE,
} from "./haze.js";

const SW = 45, SH = 80;
const OPEN = { w: 160, h: 90, left: 0.62, immersive: true };
const VIDEO = { ...OPEN, video: { x: 99.2, y: 0, w: 60.8, h: 90 } };
const CLOSED = { w: 160, h: 90, left: null, immersive: false };
const BLUE = [30, 70, 200];
const RED = [210, 50, 30];

function source(pixel, w = SW, h = SH) {
  const data = new Uint8ClampedArray(w * h * 4);
  for (let y = 0; y < h; y++) {
    for (let x = 0; x < w; x++) data.set([...pixel(x, y), 255], (y * w + x) * 4);
  }
  return { data, w, h };
}

test("Oklab round-trips sRGB and warpHue vacates the mud arc", () => {
  for (const rgb of [[0.12, 0.27, 0.78], [0.82, 0.2, 0.12], [0.5, 0.5, 0.5]]) {
    const out = fromOklab(...toOklab(...rgb));
    for (let c = 0; c < 3; c++) expect(Math.abs(out[c] - rgb[c])).toBeLessThan(1e-4);
  }
  expect(warpHue(90)).toBeLessThanOrEqual(54);
  expect(warpHue(100)).toBeGreaterThanOrEqual(138);
  expect(clayOf(54)).toBe(1);
  expect(clayOf(138)).toBe(0);
});

test("parseFrost, parseEdge, toneOf, and solidSource produce valid GPU inputs", () => {
  expect(parseFrost("blur(36px) saturate(1.45) brightness(0.7)", 5)).toEqual({
    sigma: 7.2, saturate: 1.45, brightness: 0.7,
  });
  expect(parseFrost("none", 5)).toBe(null);
  expect(parseEdge("brightness(1.2) saturate(1.5)", "rgba(15, 16, 22, 0.6)")).toMatchObject({
    gain: 1.2, saturate: 1.5, alpha: 0.6,
  });
  expect(parseEdge("none", "rgba(0,0,0,0.5)")).toBe(null);
  expect(toneOf(new Uint8Array([10, 20, 30, 255, 30, 40, 50, 255]))).toEqual([20, 30, 40]);
  const solid = solidSource([0.5, 0.25, 0.75]);
  expect([solid.w, solid.h, solid.data[0]]).toEqual([4, 4, 128]);
  expect(luminance(1, 1, 1)).toBeCloseTo(1, 4);
});

test("cropBorders trims letterbox bars and prepare computes GPU layout plans", () => {
  const src = source((x, y) => (y > 27 && y < 53 ? [200, 60, 40] : [4, 4, 4]));
  expect(cropBorders(src.data, SW, SH)).toEqual([0, 28, SW, 53]);
  const plan = prepare(src, VIDEO, [0.92, 0.62, 0.66], 1);
  expect(plan.seam).not.toBeNull();
  expect(plan.cols.length).toBe(VIDEO.w * 4);
  expect(plan.ycap).toBeLessThan(CEILING.peak);
  const closed = prepare(src, CLOSED, [0.92, 0.62, 0.66], RESTRAINED);
  expect(closed.cols).toBeNull();
  expect(closed.closed).not.toBeNull();
});

test("lightOf measures type bands and isBlank detects dark frames", () => {
  const src = source((x, y) => (y > SH * 0.62 ? [255, 255, 255] : [0, 0, 0]));
  const video = lightOf(src, framing(src, OPEN).shown);
  expect(video.bottom).toBeGreaterThan(0.95);
  expect(video.top).toBeLessThan(0.01);
  expect(isBlank(source(() => [3, 3, 5]))).toBe(true);
  expect(isBlank(source((x, y) => (x === 20 && y === 40 ? [180, 160, 90] : [3, 3, 5])))).toBe(false);
});

test("loop signature medoid identifies representative frame and cut threshold", () => {
  const rect = [0, 0, SW, SH];
  const a = signatureOf(source((x) => (x < SW / 2 ? BLUE : RED)), rect);
  const a2 = signatureOf(source((x) => (x < SW / 2 + 2 ? BLUE : RED)), rect);
  const a3 = signatureOf(source((x) => (x < SW / 2 - 1 ? BLUE : RED)), rect);
  const b = signatureOf(source(() => [40, 170, 70]), rect);
  expect(sigDistance(a, a2)).toBeLessThan(SETTLE_DISTANCE);
  expect(sigDistance(a, b)).toBeGreaterThan(SETTLE_DISTANCE);
  expect(medoid([b, a, a2, a3])).not.toBe(0);
});
