/** Shared ambient haze state, backdrop publisher, drag shift, and plane frost clip. */

const transparencyQuery = typeof window === "undefined"
  ? null : window.matchMedia?.("(prefers-reduced-transparency: reduce)");
export const transparency = $state({ reduced: transparencyQuery?.matches === true });
transparencyQuery?.addEventListener?.("change", (event) => (transparency.reduced = event.matches));

export const haze = $state({
  video: null,
  anchor: null,
  awaiting: false,
  lightTop: 1,
  lightBottom: 1,
  tone: "",
});

let onShift = null;
let backdrop = null;
const backdropListeners = new Set();

export function publishHazeBackdrop(canvas, shift = null) {
  backdrop = canvas ? { canvas, shift } : null;
  for (const fn of backdropListeners) fn(backdrop);
}

export function watchHazeBackdrop(fn) {
  backdropListeners.add(fn);
  fn(backdrop);
  return () => backdropListeners.delete(fn);
}

export function shiftHaze(edge) {
  onShift?.(edge);
}

export function watchShift(fn) {
  onShift = fn;
  return () => { if (onShift === fn) onShift = null; };
}

export function publishLight(light) {
  if (!light) return;
  if (Math.abs(haze.lightTop - light.top) > 0.01) haze.lightTop = light.top;
  if (Math.abs(haze.lightBottom - light.bottom) > 0.01) haze.lightBottom = light.bottom;
}

const planes = new Set();
let onClip = null;
let resizes = null;
let lastClip = null;

/** Svelte action marking a glass plane whose frost is clipped from the ambient haze layer. */
export function frost(node) {
  planes.add(node);
  resizes?.observe(node);
  return {
    destroy() {
      planes.delete(node);
      resizes?.unobserve(node);
      refreshFrost();
    },
  };
}

export function watchFrost(clip) {
  onClip = clip;
  lastClip = null;
  resizes = new ResizeObserver(refreshFrost);
  for (const el of planes) resizes.observe(el);
  window.addEventListener("resize", refreshFrost);
  refreshFrost();
  return () => {
    onClip = null;
    resizes.disconnect();
    resizes = null;
    window.removeEventListener("resize", refreshFrost);
  };
}

export function refreshFrost() {
  if (!onClip) return;
  const parts = [];
  const boxes = [];
  for (const el of planes) {
    const b = el.getBoundingClientRect();
    const st = getComputedStyle(el);
    const r = [st.borderTopLeftRadius, st.borderTopRightRadius, st.borderBottomRightRadius, st.borderBottomLeftRadius].map(
      (v) => parseFloat(v) || 0,
    );
    if (b.width > 0 && b.height > 0) {
      const box = { x: b.left, y: b.top, w: b.width, h: b.height, r };
      parts.push(roundRect(box));
      boxes.push(box);
    }
  }
  const clip = parts.length ? `path("${parts.join(" ")}")` : "inset(50%)";
  if (clip === lastClip) return;
  lastClip = clip;
  onClip(clip, boxes);
}

const px = (v) => Math.round(v * 100) / 100;

function roundRect({ x, y, w, h, r }) {
  const [tl, tr, br, bl] = r.map((v) => px(Math.min(v, w / 2, h / 2)));
  const arc = (k, ex, ey) => (k ? `A${k} ${k} 0 0 1 ${px(ex)} ${px(ey)}` : `L${px(ex)} ${px(ey)}`);
  return (
    `M${px(x + tl)} ${px(y)}H${px(x + w - tr)}${arc(tr, x + w, y + tr)}` +
    `V${px(y + h - br)}${arc(br, x + w - br, y + h)}H${px(x + bl)}${arc(bl, x, y + h - bl)}` +
    `V${px(y + tl)}${arc(tl, x + tl, y)}Z`
  );
}
