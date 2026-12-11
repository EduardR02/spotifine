const CANVAS_LIMIT = 1.2;
const EDGE_FADE = 96;

export const roundPanelPixel = (v) => Math.round(v * 100) / 100;

/** Fit each loop without exceeding CANVAS_LIMIT device pixels per video pixel. */
export function createPanelVideoPlacer() {
  const placements = new WeakMap();
  return (video, width, height, dpr) => {
    const nw = video.videoWidth;
    const nh = video.videoHeight;
    if (!nw || !nh) return null;
    let last = placements.get(video);
    if (last && last.width === width && last.height === height && last.dpr === dpr && last.nw === nw && last.nh === nh) {
      return last.fit;
    }

    const scale = Math.min(CANVAS_LIMIT / dpr, Math.max(width / nw, height / nh));
    const w = nw * scale;
    const h = nh * scale;
    const sx = (width - w) / 2;
    const sy = (height - h) / 2;
    if (!last) placements.set(video, last = {});
    last.width = width;
    last.height = height;
    last.dpr = dpr;
    last.nw = nw;
    last.nh = nh;
    const fit = last.fit;
    if (fit && fit.sx === sx && fit.sy === sy && fit.w === w && fit.h === h) return fit;

    Object.assign(video.style, {
      left: `${roundPanelPixel(sx)}px`,
      top: `${roundPanelPixel(sy)}px`,
      width: `${roundPanelPixel(w)}px`,
      height: `${roundPanelPixel(h)}px`,
    });
    return last.fit = { sx, sy, w, h };
  };
}

/** Preserve mask geometry across loops that leave exactly the same margins. */
export function floatVideoLayout(width, height, fit, last) {
  if (!fit) return null;
  const { sx, sy, w, h } = fit;
  const floatX = sx > 0.5;
  const floatY = sy > 0.5;
  if (!floatX && !floatY) return null;

  const x0 = floatX ? sx : 0;
  const x1 = floatX ? sx + w : width;
  const y0 = floatY ? sy : 0;
  const y1 = floatY ? sy + h : height;
  const dx = floatX ? Math.min(EDGE_FADE, sx * 3, w * 0.2) : 0;
  const dy = floatY ? Math.min(EDGE_FADE, sy * 3, h * 0.2) : 0;
  if (last && last.width === width && last.height === height && last.floatX === floatX && last.floatY === floatY
    && last.x0 === x0 && last.x1 === x1 && last.y0 === y0 && last.y1 === y1 && last.dx === dx && last.dy === dy) {
    return last;
  }
  return { width, height, x0, x1, y0, y1, floatX, floatY, dx, dy };
}
