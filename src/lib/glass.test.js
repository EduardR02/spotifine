import { expect, test } from "bun:test";
import { readFileSync } from "node:fs";
import { CEILING, TUNING, parseFrost, saturateMatrix, luminance, rgbOf, toOklab, fromOklab } from "./haze.js";

/* Verifies WCAG contrast targets for glass tokens in app.css against the worst-case haze ceiling. */

const css = readFileSync(new URL("../styles/app.css", import.meta.url), "utf8");
const token = (name) => {
  const m = css.match(new RegExp(`${name}:\\s*([^;]+);`));
  if (!m) throw new Error(`no ${name}`);
  return m[1].trim();
};
const rgba = (v) => {
  const m = v.match(/rgba?\(\s*([\d.]+)[ ,]+([\d.]+)[ ,]+([\d.]+)\s*[/,]\s*([\d.]+)\s*\)/);
  return { rgb: [m[1], m[2], m[3]].map((c) => Number(c) / 255), a: Number(m[4]) };
};
const wash = (v) => {
  const m = v.match(/var\((--[\w-]+)\)\s+([\d.]+)%/);
  return { rgb: rgbOf(token(m[1])), a: Number(m[2]) / 100 };
};
const sheenOf = () => Number(token("--glass-sheen").match(/rgba\(255, 255, 255, ([\d.]+)\)/)[1]);
const Y = ([r, g, b]) => luminance(r, g, b);
const over = (bg, rgb, a) => bg.map((v, i) => v * (1 - a) + rgb[i] * a);
const contrast = (fg, bg) => (Y(fg) + 0.05) / (Y(bg) + 0.05);
const clamp01 = (v) => Math.min(1, Math.max(0, v));

const { G_CMAX, P_PEAK, HK_C, HK_BLUE, HK_A, HK_B } = TUNING.floats;
const reachable = (r, g, b) => {
  if (luminance(r, g, b) > CEILING.peak) return false;
  const [L, A, B] = toOklab(r, g, b);
  const C = Math.hypot(A, B);
  return C <= G_CMAX && L + HK_C * C + HK_BLUE * Math.max(0, A * HK_A + B * HK_B) <= P_PEAK;
};

const chain = (value) => [...value.matchAll(/(saturate|brightness)\(\s*([\d.]+)\s*\)/g)]
  .map(([, fn, amount]) => [fn, Number(amount)]);

function through(rgb, steps) {
  let c = rgb;
  for (const [fn, amount] of steps) {
    if (fn === "brightness") c = c.map((v) => clamp01(v * amount));
    else {
      const m = saturateMatrix(amount);
      c = [0, 1, 2].map((i) => clamp01(m[i * 3] * c[0] + m[i * 3 + 1] * c[1] + m[i * 3 + 2] * c[2]));
    }
  }
  return c;
}

function brightestOver(steps, N, filter = null) {
  let worst = [0, 0, 0], wy = -1;
  for (let i = 0; i <= N; i++) for (let j = 0; j <= N; j++) for (let q = 0; q <= N; q++) {
    const r = i / N, g = j / N, b = q / N;
    if (filter && !filter(r, g, b)) continue;
    const f = through([r, g, b], steps);
    const y = Y(f);
    if (y > wy) { wy = y; worst = f; }
  }
  return worst;
}

const brightestFrost = (frost) => brightestOver([["saturate", frost.saturate], ["brightness", frost.brightness]], 63, reachable);
const brightestThrough = (steps) => brightestOver(steps, 31);

const TYPE = { "--fg": 7, "--fg-2": 4.5, "--fg-3": 3 };
function holds(surface, grounds) {
  for (const [where, bg] of grounds) {
    for (const [name, target] of Object.entries(TYPE)) {
      const c = contrast(rgbOf(token(name)), bg);
      if (c < target) throw new Error(`${name} on ${surface}, ${where}: ${c.toFixed(2)} under ${target}`);
      expect(c).toBeGreaterThanOrEqual(target);
    }
  }
}

test("type on the glass planes keeps its contrast over the brightest haze", () => {
  const floor = brightestFrost(parseFrost(token("--frost-plane"), 1));
  const sheen = sheenOf(), hover = rgba(token("--hover")), rest = rgba(token("--hover-rest"));
  const pool = Number(token("--hover-pool-a")), lift = rgba(token("--lift-card"));
  expect(1 - (1 - rest.a) * (1 - pool)).toBeLessThanOrEqual(hover.a + 1e-4);

  for (const plane of ["--tint-chrome", "--tint-pane"]) {
    const tint = rgba(token(plane));
    const glass = over(floor, tint.rgb, tint.a);
    const sheened = over(glass, [1, 1, 1], sheen);
    holds(plane, [
      ["plain", glass],
      ["sheen", sheened],
      ["hovered row", over(over(sheened, rest.rgb, rest.a), [1, 1, 1], pool)],
      ["card", over(over(glass, lift.rgb, lift.a), [1, 1, 1], sheen)],
      ["hovered card", over(over(glass, hover.rgb, hover.a), [1, 1, 1], sheen)],
    ]);
  }
});

test("a selected row in the rail keeps its contrast over the brightest haze", () => {
  const floor = brightestFrost(parseFrost(token("--frost-plane"), 1));
  const tint = rgba(token("--tint-chrome"));
  const chrome = over(over(floor, tint.rgb, tint.a), [1, 1, 1], sheenOf());
  const dense = rgba(token("--tint-active")), raise = rgba(token("--raise-2"));
  const l = Number(token("--sel-light-l")), cMax = Number(token("--sel-light-c")), a = Number(token("--sel-light-a"));
  const lights = [[raise.rgb, raise.a]];
  for (const c of [0, cMax / 2, cMax]) {
    for (let h = 0; h < 360; h += 10) {
      const rad = (h * Math.PI) / 180;
      lights.push([fromOklab(l, c * Math.cos(rad), c * Math.sin(rad)), a]);
    }
  }

  for (const [selector, hue] of [
    [".nav-item.active", "--accent-wash"],
    [".lib-row.active", "--accent-wash"],
    [".lib-row.liked-row.active", "--saved-wash"],
  ]) {
    const w = wash(token(hue));
    holds(selector, lights.map(([rgb, alpha]) => [
      `light ${rgb.map((v) => v.toFixed(2))}`,
      over(over(over(chrome, dense.rgb, dense.a), rgb, alpha), w.rgb, w.a),
    ]));
  }
});

test("popups keep their contrast over anything, a white cover included", () => {
  const tint = rgba(token("--tint-overlay"));
  const base = over(brightestThrough(chain(token("--frost-overlay"))), tint.rgb, tint.a);
  const sheened = over(base, [1, 1, 1], sheenOf());
  holds("an overlay", [["centre", base], ["sheen", sheened]]);
  for (const [where, bg] of [["centre", base], ["sheen", sheened]]) {
    const c = contrast(rgbOf(token("--fg")), over(bg, [1, 1, 1], 0.08));
    if (c < 7) throw new Error(`--fg on a lit item, ${where}: ${c.toFixed(2)} under 7`);
    expect(c).toBeGreaterThanOrEqual(7);
  }
});

test("a popup shows what is behind it rather than going opaque", () => {
  const pane = [0.12, 0.13, 0.16];
  const seen = through(pane, chain(token("--frost-overlay")));
  for (let c = 0; c < 3; c++) expect(seen[c]).toBeGreaterThanOrEqual(pane[c] * 0.6);
  expect(seen[2] - seen[0]).toBeGreaterThan(pane[2] - pane[0]);
});

test("the now-playing details keep their contrast over a white frame of the Canvas", () => {
  const tint = rgba(token("--tint-video"));
  const frost = token("--frost-video");
  expect(frost).toContain("brightness(var(--video-gain, 1))");
  let brightest = [0, 0, 0];
  for (const gain of [1, 2, 3.3, 8]) {
    const out = brightestThrough(chain(frost.replace("var(--video-gain, 1)", String(gain))));
    if (Y(out) > Y(brightest)) brightest = out;
  }
  const glass = over(brightest, tint.rgb, tint.a);
  const lift = rgba(token("--lift-card")), hover = rgba(token("--hover"));
  holds("the details", [
    ["card", over(over(glass, lift.rgb, lift.a), [1, 1, 1], sheenOf())],
    ["hovered card", over(over(glass, hover.rgb, hover.a), [1, 1, 1], sheenOf())],
  ]);
});

test("the button tier and the field keep their type legible on the planes", () => {
  const floor = brightestFrost(parseFrost(token("--frost-plane"), 1));
  const rest = rgba(token("--raise-1")), lit = rgba(token("--raise-2"));
  const round = rgba(token("--hover-2")), shade = rgba("rgb(0 0 0 / 0.22)");
  for (const plane of ["--tint-chrome", "--tint-pane"]) {
    const tint = rgba(token(plane));
    const glass = over(over(floor, tint.rgb, tint.a), [1, 1, 1], sheenOf());
    const checks = [
      ["--fg-1", "a pill at rest", over(glass, rest.rgb, rest.a), 4.5],
      ["--fg", "a lit pill", over(glass, lit.rgb, lit.a), 7],
      ["--fg", "a lit round button", over(glass, round.rgb, round.a), 7],
      ["--fg-2", "a field's placeholder", over(glass, shade.rgb, shade.a), 4.5],
      ["--fg", "a field's text", over(glass, shade.rgb, shade.a), 7],
    ];
    for (const [name, where, bg, target] of checks) {
      const c = contrast(rgbOf(token(name)), bg);
      if (c < target) throw new Error(`${name} on ${plane}, ${where}: ${c.toFixed(2)} under ${target}`);
      expect(c).toBeGreaterThanOrEqual(target);
    }
  }
  expect(contrast(rgbOf(token("--foam")), rgbOf(token("--bg-0")))).toBeGreaterThanOrEqual(7);
});
