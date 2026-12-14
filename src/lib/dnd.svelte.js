/**
 * Drag-and-drop controller for track reorder, track-to-playlist copy, and library rail moves.
 * Spatial hit-testing runs in rAF only while moving/autoscrolling; DOM ghost stays outside Svelte.
 */
import { api, isWritablePlaylist, library, promotePlaylist, ui } from "./state.svelte.js";

export const trackDrag = $state({
  active: false,
  track: null,
  uri: "",
  sourcePlaylistId: null,
  sourceIndex: -1,
  sourceListEl: null,
  listEl: null,
  slot: -1,
});

export const railDrag = $state({ active: false, item: null, target: undefined });

const zones = new Set();

export function registerReorderZone(el, meta) {
  const zone = { el, meta };
  zones.add(zone);
  return () => {
    zones.delete(zone);
    if (press?.kind === "track" && press.ctx.ownerEl === el) endDrag(false);
  };
}

let gestureEndedAt = -1e9;
export const justDragged = () => performance.now() - gestureEndedAt < 350;

const PRESS_THRESHOLD = 6;
const EDGE_BAND = 64;
const MAX_SCROLL_SPEED = 1100;
const ROW_H = 48; // tracks --row-h
const PILL_MAX_WIDTH = 260;
const PILL_ANCHOR_X = 18;
const PILL_ANCHOR_Y = ROW_H / 2;
const GHOST_SCALE = 1.028;

let press = null;
let pointerX = 0;
let pointerY = 0;
let ghostWrap = null;
let pillEl = null;
let originRect = null;
let layer = null;
let rafId = 0;
let lastFrame = 0;
let scrollers = [];

export function pressTrack(ctx) {
  if (press) return;
  const e = ctx.event;
  if (e.button !== 0 || e.isPrimary === false) return;
  const t = ctx.track;
  if (!t?.uri || t.unavailable) return;
  hold("track", ctx, e);
}

function hold(kind, ctx, e) {
  press = {
    kind, active: false, ctx, pointerId: e.pointerId, rowEl: ctx.rowEl,
    startX: e.clientX, startY: e.clientY, grabX: 0, grabY: 0, dropRow: null, dropQueue: null, railTarget: undefined,
  };
  window.addEventListener("pointermove", onPressMove);
  window.addEventListener("pointerup", onPressUp);
  window.addEventListener("pointercancel", onPressCancel);
  window.addEventListener("keydown", onPressKey, true);
  window.addEventListener("blur", onWindowBlur);
}

export function pressLibraryItem(ctx) {
  if (press) return;
  const e = ctx.event;
  if (e.button !== 0 || e.isPrimary === false || !ctx.item) return;
  hold("library", ctx, e);
}

function railHit(x, y) {
  const el = document.elementFromPoint(x, y);
  if (!el?.closest?.(".lib-list")) return undefined;
  const heading = el.closest("[data-folder]");
  if (heading) return heading.dataset.folder;
  const row = el.closest("[data-parent]");
  return row ? row.dataset.parent || null : null;
}

function railTargetAt(held, x, y) {
  const target = railHit(x, y);
  if (target === undefined) return undefined;
  if (held.railTarget && target === held.railTarget.raw) return held.railTarget.value;
  const value = held.ctx.accepts(target) ? target : undefined;
  held.railTarget = { raw: target, value };
  return value;
}

function releaseListeners() {
  window.removeEventListener("pointermove", onPressMove);
  window.removeEventListener("pointerup", onPressUp);
  window.removeEventListener("pointercancel", onPressCancel);
  window.removeEventListener("keydown", onPressKey, true);
  window.removeEventListener("blur", onWindowBlur);
}

function onWindowBlur() { if (press) endDrag(false); }

function onPressMove(e) {
  if (!press || e.pointerId !== press.pointerId) return;
  pointerX = e.clientX;
  pointerY = e.clientY;
  if (press.active) { scheduleFrame(); return; }
  const dx = e.clientX - press.startX;
  const dy = e.clientY - press.startY;
  if (dx * dx + dy * dy < PRESS_THRESHOLD * PRESS_THRESHOLD) return;
  activate();
}

function onPressKey(e) {
  if (!press || e.key !== "Escape") return;
  e.preventDefault();
  e.stopPropagation();
  endDrag(false);
}

function onPressUp(e) {
  if (!press || e.pointerId !== press.pointerId) return;
  pointerX = e.clientX;
  pointerY = e.clientY;
  endDrag(press.active);
}

function onPressCancel(e) {
  if (!press || e.pointerId !== press.pointerId) return;
  endDrag(false);
}

function activate() {
  const ctx = press.ctx;
  press.active = true;
  layer = ensureLayer();
  ghostWrap = buildGhost(press.rowEl);

  if (press.kind === "library") {
    Object.assign(railDrag, { active: true, item: ctx.item, target: undefined });
    scrollers = [];
    const rail = press.rowEl.closest(".lib-list");
    if (rail) {
      scrollers.push(rail);
      rail.addEventListener("scroll", scheduleFrame, { passive: true });
    }
    document.documentElement.classList.add("dragging-track");
    positionGhost();
    lastFrame = performance.now();
    scheduleFrame();
    return;
  }

  Object.assign(trackDrag, {
    active: true, track: ctx.track, uri: ctx.track.uri,
    sourcePlaylistId: ctx.playlistId ?? null, sourceIndex: ctx.index, sourceListEl: ctx.ownerEl ?? null, listEl: null, slot: -1,
  });

  scrollers = [];
  const paneScroller = press.rowEl.closest(".scroll");
  if (paneScroller) scrollers.push(paneScroller);
  const rail = document.querySelector(".lib-list");
  if (rail && rail !== paneScroller) scrollers.push(rail);
  for (const el of scrollers) el.addEventListener("scroll", scheduleFrame, { passive: true });

  document.documentElement.classList.add("dragging-track");
  positionGhost();
  lastFrame = performance.now();
  scheduleFrame();
}

function ensureLayer() {
  let el = document.getElementById("drag-layer");
  if (!el) {
    el = document.createElement("div");
    el.id = "drag-layer";
    document.body.appendChild(el);
  }
  return el;
}

function buildGhost(rowEl) {
  const rect = rowEl.getBoundingClientRect();
  originRect = rect;
  press.grabX = pointerX - rect.left;
  press.grabY = pointerY - rect.top;

  const wrap = document.createElement("div");
  wrap.className = "tl-drag-ghost";
  const pill = document.createElement("div");
  pill.className = "tl-drag-pill glass-overlay";
  const art = rowEl.querySelector(".c-art, .art");
  if (art) pill.appendChild(art.cloneNode(true));
  const title = rowEl.querySelector(".c-title, .lib-name, .lib-folder-name");
  if (title) pill.appendChild(title.cloneNode(true));
  wrap.appendChild(pill);
  layer.appendChild(wrap);
  pillEl = pill;

  wrap.style.width = "max-content";
  const pillWidth = Math.min(pill.getBoundingClientRect().width, PILL_MAX_WIDTH);
  wrap.style.width = `${rect.width}px`;
  pill.style.marginLeft = "0px";
  pill.style.marginTop = "0px";
  void wrap.offsetWidth;
  wrap.style.width = `${pillWidth}px`;
  pill.style.marginLeft = `${(press.grabX - PILL_ANCHOR_X) / GHOST_SCALE}px`;
  pill.style.marginTop = `${(press.grabY - PILL_ANCHOR_Y) / GHOST_SCALE}px`;
  return wrap;
}

function positionGhost() {
  if (!ghostWrap) return;
  ghostWrap.style.transform =
    `translate3d(${pointerX - press.grabX}px, ${pointerY - press.grabY}px, 0) scale(${GHOST_SCALE})`;
}

const bandPenetration = (distance) => { const t = 1 - distance / EDGE_BAND; return t * t; };

function hitTest(x, y, held = press) {
  let zoneEl = null;
  let slot = -1;
  for (const z of zones) {
    if (!z.el.isConnected) continue;
    const sameZone = z.el === held?.ctx.ownerEl;
    const meta = z.meta();
    const siblingZone = !sameZone && !!held?.ctx.reorderGroup && meta.reorderGroup === held.ctx.reorderGroup;
    if (!sameZone && !siblingZone) continue;
    const r = z.el.getBoundingClientRect();
    if (x < r.left || x > r.right || y < r.top || y > r.bottom) continue;
    if (sameZone) {
      if (meta.source !== held.ctx.source) continue;
      const from = meta.indexOf(held.ctx.occurrence, held.ctx.multiplicity);
      if (meta.canReorder && meta.length > 0 && from >= 0) {
        trackDrag.sourceIndex = from;
        const last = meta.length - 1;
        const raw = Math.round((y - r.top) / ROW_H);
        if (raw <= from) slot = Math.max(0, Math.min(last, raw));
        else if (raw === from + 1) slot = Math.min(last, from + 1);
        else slot = Math.max(0, Math.min(last, raw - 1));
        zoneEl = z.el;
      }
      break;
    } else if (meta.canReorder) {
      slot = Math.max(0, Math.min(meta.length, Math.round((y - r.top) / ROW_H)));
      zoneEl = z.el;
      break;
    }
  }
  const under = zoneEl ? null : document.elementFromPoint(x, y);
  const canDropPlaylist = !!held?.ctx.track?.uri?.startsWith("spotify:track:");
  const dropRow = canDropPlaylist ? (under?.closest?.(".lib-row[data-pid]") ?? null) : null;
  const dropQueue = dropRow ? null : (under?.closest?.("[data-drop-queue]") ?? null);
  return { zoneEl, slot, dropRow, dropQueue };
}

function scheduleFrame() {
  if (!press?.active || rafId) return;
  lastFrame = performance.now();
  rafId = requestAnimationFrame(frame);
}

function frame(now) {
  rafId = 0;
  if (!press?.active) return;
  const dt = Math.max(0, Math.min(48, now - lastFrame)) / 1000;
  lastFrame = now;
  let scrolling = false;

  for (const el of scrollers) {
    const maxScroll = el.scrollHeight - el.clientHeight;
    if (maxScroll <= 0) continue;
    const r = el.getBoundingClientRect();
    if (pointerX < r.left || pointerX > r.right) continue;
    const fromTop = pointerY - r.top;
    const fromBottom = r.bottom - pointerY;
    if (fromTop >= 0 && fromTop < EDGE_BAND) {
      el.scrollTop -= MAX_SCROLL_SPEED * bandPenetration(fromTop) * dt;
      scrolling ||= el.scrollTop > 0;
    } else if (fromBottom >= 0 && fromBottom < EDGE_BAND) {
      el.scrollTop += MAX_SCROLL_SPEED * bandPenetration(fromBottom) * dt;
      scrolling ||= el.scrollTop < maxScroll;
    }
  }

  if (press.kind === "library") {
    const target = railTargetAt(press, pointerX, pointerY);
    if (railDrag.target !== target) railDrag.target = target;
  } else {
    const { zoneEl, slot, dropRow, dropQueue } = hitTest(pointerX, pointerY);
    if (trackDrag.listEl !== zoneEl) trackDrag.listEl = zoneEl;
    if (trackDrag.slot !== slot) trackDrag.slot = slot;
    press.dropRow = dropRow;
    press.dropQueue = dropQueue;
  }

  positionGhost();
  if (scrolling) rafId = requestAnimationFrame(frame);
}

function endDrag(commit) {
  const p = press;
  press = null;
  releaseListeners();
  cancelAnimationFrame(rafId);
  rafId = 0;
  for (const el of scrollers) el.removeEventListener("scroll", scheduleFrame);
  scrollers = [];

  if (p?.kind === "library") {
    const wasActive = railDrag.active;
    let moved = false;
    if (commit && wasActive) {
      const target = railTargetAt(p, pointerX, pointerY);
      if (target !== undefined) { p.ctx.drop(target); moved = true; }
    }
    Object.assign(railDrag, { active: false, item: null, target: undefined });
    if (wasActive) {
      document.documentElement.classList.remove("dragging-track");
      retireGhost(moved ? "dissolve" : "return");
      gestureEndedAt = performance.now();
      suppressReleaseClick();
    }
    return;
  }

  const d = trackDrag;
  const wasActive = d.active;
  let outcome = "cancel";

  let source = null;
  if (p) {
    for (const zone of zones) {
      if (zone.el === p.ctx.ownerEl && zone.el.isConnected && zone.meta().source === p.ctx.source) {
        source = zone;
        break;
      }
    }
  }
  if (commit && wasActive && source && source.meta().indexOf(p.ctx.occurrence, p.ctx.multiplicity) >= 0) {
    const hit = hitTest(pointerX, pointerY, p);
    d.listEl = hit.zoneEl;
    d.slot = hit.slot;
    p.dropRow = hit.dropRow;
    p.dropQueue = hit.dropQueue;
    let matched = null;
    if (d.listEl) for (const z of zones) if (z.el === d.listEl) { matched = z; break; }
    if (matched && matched === source) {
      const meta = matched.meta();
      const from = meta.indexOf(p.ctx.occurrence, p.ctx.multiplicity);
      const to = d.slot;
      if (meta.canReorder && from >= 0 && to !== from && to >= 0 && to < meta.length) {
        meta.run(from, to);
        outcome = "reorder";
      }
    } else if (matched && matched !== source) {
      const sourceMeta = source.meta();
      const targetMeta = matched.meta();
      const from = sourceMeta.indexOf(p.ctx.occurrence, p.ctx.multiplicity);
      if (sourceMeta.runCross && from >= 0 && d.slot >= 0 && d.slot <= targetMeta.length) {
        sourceMeta.runCross(from, targetMeta.groupOffset ?? 0, d.slot);
        outcome = "reorder";
      }
    } else if (p.dropRow) {
      const pid = p.dropRow.dataset.pid;
      const target = library.find((pl) => pl.id === pid);
      if (pid && pid !== d.sourcePlaylistId && isWritablePlaylist(target)) {
        commitToPlaylist(target, d.uri, p.dropRow);
        outcome = "playlist";
      }
    } else if (p.dropQueue && d.track) {
      commitToQueue(d.track, p.ctx.queueSource ?? "", p.dropQueue);
      outcome = "queue";
    }
  }

  Object.assign(d, { active: false, track: null, uri: "", sourcePlaylistId: null, sourceIndex: -1, sourceListEl: null, listEl: null, slot: -1 });
  if (wasActive) {
    document.documentElement.classList.remove("dragging-track");
    retireGhost(outcome === "cancel" ? "return" : "dissolve");
    gestureEndedAt = performance.now();
    suppressReleaseClick();
  }
}

let releaseGuardTimer = 0;
let disarmReleaseGuard = null;

/** Swallow the synthetic click fired at release so ArtistLinks spans don't navigate after a drag. */
function suppressReleaseClick() {
  disarmReleaseGuard?.();
  const swallow = (e) => { disarm(); e.preventDefault(); e.stopPropagation(); };
  const disarm = () => {
    document.removeEventListener("click", swallow, true);
    clearTimeout(releaseGuardTimer);
    if (disarmReleaseGuard === disarm) disarmReleaseGuard = null;
  };
  disarmReleaseGuard = disarm;
  document.addEventListener("click", swallow, true);
  releaseGuardTimer = setTimeout(disarm, 400);
}

function commitToPlaylist(target, uri, rowEl) {
  api.addPlaylistTracks(target.id, [uri])
    .then(() => {
      if (rowEl?.isConnected) pulse(rowEl);
      promotePlaylist(target.id);
      api.touchPlaylistActivity(target.id).catch(() => {});
    })
    .catch((reason) => {
      ui.error = `Could not add to ${target.name}. ${reason instanceof Error ? reason.message : String(reason ?? "")}`.trim();
    });
}

function commitToQueue(track, context, targetEl) {
  api.addQueue(track, context)
    .then(() => {
      if (targetEl?.isConnected) pulseAccent(targetEl);
    })
    .catch((reason) => {
      ui.error = `Could not add to queue. ${reason instanceof Error ? reason.message : String(reason ?? "")}`.trim();
    });
}

function pulseAccent(el) {
  try {
    el.animate(
      [{ background: "color-mix(in srgb, var(--accent) 22%, transparent)" }, { background: "rgba(255,255,255,0)" }],
      { duration: 550, easing: "ease-out" },
    );
  } catch { /* animations unsupported */ }
}

function pulse(rowEl) {
  try {
    rowEl.animate(
      [{ background: "color-mix(in srgb, var(--rose-ink) 22%, transparent)" }, { background: "rgba(255,255,255,0)" }],
      { duration: 550, easing: "ease-out" },
    );
  } catch { /* WAAPI unavailable */ }
}

function retireGhost(mode) {
  if (!ghostWrap) return;
  const wrap = ghostWrap;
  const pill = pillEl;
  ghostWrap = null;
  pillEl = null;

  if (mode === "return" && originRect) {
    const flight = "220ms cubic-bezier(0.2, 0, 0, 1)";
    wrap.style.transition = `transform ${flight}, width ${flight}, opacity 220ms linear`;
    wrap.style.transform = `translate3d(${originRect.left}px, ${originRect.top}px, 0) scale(1)`;
    wrap.style.width = `${originRect.width}px`;
    if (pill) {
      pill.style.transition = `margin-left ${flight}, margin-top ${flight}`;
      pill.style.marginLeft = "0px";
      pill.style.marginTop = "0px";
    }
    wrap.style.opacity = "0.55";
    setTimeout(() => wrap.remove(), 240);
  } else {
    wrap.style.transition = "opacity 130ms linear";
    wrap.style.opacity = "0";
    setTimeout(() => wrap.remove(), 150);
  }
}
