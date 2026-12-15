/**
 * Drag-and-drop controller for track reorder, track-to-playlist copy, and library rail moves.
 * Spatial hit-testing runs in rAF only while moving/autoscrolling; DOM ghost stays outside Svelte.
 */
import { api, isWritablePlaylist, library, promotePlaylist, ui } from "./state.svelte.js";
import { isBlockMoveNoop } from "./track-selection.js";
import { sameRailTarget } from "./sidebar-dnd.js";

export const trackDrag = $state({
  active: false,
  track: null,
  tracks: [],
  uri: "",
  count: 0,
  canDropPlaylist: false,
  sourcePlaylistId: null,
  sourceIndex: -1,
  sourceIndices: [],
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
const PILL_MAX_WIDTH = 264;
const PILL_MULTI_MAX_WIDTH = 296;
const PILL_ANCHOR_X = 18;
const PILL_ANCHOR_Y = ROW_H / 2;

let press = null;
let pointerX = 0;
let pointerY = 0;
let ghostWrap = null;
let pillEl = null;
let ghostHintEl = null;
let ghostHintSig = "";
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
  const batch = Array.isArray(ctx.tracks) && ctx.tracks.length > 1 ? ctx.tracks : null;
  if (batch) {
    if (!batch.some((item) => item?.uri)) return;
  } else if (!t?.uri || t.unavailable) {
    return;
  }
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

export function cancelRailDrag() {
  if (press?.kind === "library") endDrag(false);
}

function updateGhostHint(target) {
  if (!ghostHintEl) return;
  let mode = "";
  let text = "";
  if (target?.kind === "merge") {
    mode = "merge";
    text = `Add songs to “${target.playlistName}”`;
  } else if (target?.kind === "folder") {
    mode = "folder";
    text = target.folderId ? `Move into “${target.folderName}”` : "Move to top level";
  }
  const sig = `${mode}\u0000${text}`;
  if (sig === ghostHintSig) return;
  ghostHintSig = sig;
  if (mode) {
    ghostHintEl.dataset.mode = mode;
    ghostHintEl.textContent = text;
    ghostHintEl.classList.add("visible");
  } else {
    ghostHintEl.classList.remove("visible");
  }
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
  const dragTracks = press.kind === "track"
    ? (Array.isArray(ctx.tracks) && ctx.tracks.length > 0 ? ctx.tracks : [ctx.track])
    : [];
  const dragIndices = press.kind === "track"
    ? (Array.isArray(ctx.indices) && ctx.indices.length > 0 ? ctx.indices : [ctx.index])
    : [];
  ghostWrap = buildGhost(press.rowEl, press.kind === "track" ? dragTracks.length : 1);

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

  const canDropPlaylist = dragTracks.some((t) => !!t?.uri?.startsWith("spotify:track:") && !t.unavailable);

  Object.assign(trackDrag, {
    active: true,
    track: ctx.track,
    tracks: dragTracks,
    uri: ctx.track.uri ?? "",
    count: dragTracks.length,
    canDropPlaylist,
    sourcePlaylistId: ctx.playlistId ?? null,
    sourceIndex: ctx.index,
    sourceIndices: dragIndices,
    sourceListEl: ctx.ownerEl ?? null,
    listEl: null,
    slot: -1,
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

function buildGhost(rowEl, count = 1) {
  const rect = rowEl.getBoundingClientRect();
  originRect = rect;
  press.grabX = pointerX - rect.left;
  press.grabY = pointerY - rect.top;

  const wrap = document.createElement("div");
  wrap.className = count > 1 ? "tl-drag-ghost multi" : "tl-drag-ghost";

  const card = document.createElement("div");
  card.className = "tl-drag-card";

  if (count >= 3) {
    const stack2 = document.createElement("div");
    stack2.className = "tl-drag-stack tl-drag-stack-2";
    card.appendChild(stack2);
  }
  if (count >= 2) {
    const stack1 = document.createElement("div");
    stack1.className = "tl-drag-stack tl-drag-stack-1";
    card.appendChild(stack1);
  }

  const pill = document.createElement("div");
  pill.className = "tl-drag-pill glass-overlay";
  const art = rowEl.querySelector(".c-art, .art");
  if (art) pill.appendChild(art.cloneNode(true));
  const title = rowEl.querySelector(".c-title, .lib-name, .lib-folder-name");
  if (title) pill.appendChild(title.cloneNode(true));
  if (count > 1) {
    const badge = document.createElement("span");
    badge.className = "tl-drag-badge tnum";
    badge.textContent = String(count);
    pill.appendChild(badge);
  }
  card.appendChild(pill);

  ghostHintEl = null;
  ghostHintSig = "";
  if (press.kind === "library") {
    const hint = document.createElement("div");
    hint.className = "rail-drag-hint glass-overlay";
    card.appendChild(hint);
    ghostHintEl = hint;
  }

  wrap.appendChild(card);
  layer.appendChild(wrap);
  pillEl = card;

  wrap.style.width = "max-content";
  const maxWidth = count > 1 ? PILL_MULTI_MAX_WIDTH : PILL_MAX_WIDTH;
  const pillWidth = Math.ceil(Math.min(pill.getBoundingClientRect().width, maxWidth));
  wrap.style.width = `${Math.round(rect.width)}px`;
  card.style.marginLeft = "0px";
  card.style.marginTop = "0px";
  void wrap.offsetWidth;
  wrap.style.width = `${pillWidth}px`;
  card.style.marginLeft = `${Math.round(press.grabX - PILL_ANCHOR_X)}px`;
  card.style.marginTop = `${Math.round(press.grabY - PILL_ANCHOR_Y)}px`;
  return wrap;
}

function positionGhost() {
  if (!ghostWrap) return;
  const x = Math.round(pointerX - press.grabX);
  const y = Math.round(pointerY - press.grabY);
  ghostWrap.style.transform = `translate3d(${x}px, ${y}px, 0)`;
}

const bandPenetration = (distance) => { const t = 1 - distance / EDGE_BAND; return t * t; };

function resolveDraggedIndices(meta, ctx) {
  const occs = Array.isArray(ctx.occurrences) && ctx.occurrences.length > 0
    ? ctx.occurrences
    : [{ key: ctx.occurrence, multiplicity: ctx.multiplicity }];
  const out = [];
  const seen = new Set();
  for (const occ of occs) {
    const idx = meta.indexOf(occ.key, occ.multiplicity);
    if (idx >= 0 && !seen.has(idx)) {
      seen.add(idx);
      out.push(idx);
    }
  }
  out.sort((a, b) => a - b);
  return out;
}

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
      const resolved = resolveDraggedIndices(meta, held.ctx);
      if (meta.canReorder && meta.length > 0 && resolved.length > 0) {
        if (resolved.length > 1) {
          trackDrag.sourceIndices = resolved;
          trackDrag.sourceIndex = resolved[0];
          slot = Math.max(0, Math.min(meta.length, Math.round((y - r.top) / ROW_H)));
        } else {
          const from = resolved[0];
          trackDrag.sourceIndex = from;
          trackDrag.sourceIndices = [from];
          const last = meta.length - 1;
          const raw = Math.round((y - r.top) / ROW_H);
          if (raw <= from) slot = Math.max(0, Math.min(last, raw));
          else if (raw === from + 1) slot = Math.min(last, from + 1);
          else slot = Math.max(0, Math.min(last, raw - 1));
        }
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
  const dragTracks = Array.isArray(held?.ctx?.tracks) && held.ctx.tracks.length > 0
    ? held.ctx.tracks
    : (held?.ctx?.track ? [held.ctx.track] : []);
  const canDropPlaylist = dragTracks.some((t) => !!t?.uri?.startsWith("spotify:track:") && !t.unavailable);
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
    const target = press.ctx.resolve(pointerX, pointerY, press.railTarget);
    press.railTarget = target;
    if (!sameRailTarget(railDrag.target, target)) railDrag.target = target;
    updateGhostHint(target);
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
      const target = p.ctx.resolve(pointerX, pointerY, p.railTarget);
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
  const sourceIndices = source && p ? resolveDraggedIndices(source.meta(), p.ctx) : [];
  if (commit && wasActive && source && sourceIndices.length > 0) {
    const hit = hitTest(pointerX, pointerY, p);
    d.listEl = hit.zoneEl;
    d.slot = hit.slot;
    p.dropRow = hit.dropRow;
    p.dropQueue = hit.dropQueue;
    let matched = null;
    if (d.listEl) for (const z of zones) if (z.el === d.listEl) { matched = z; break; }
    const isMulti = (p.ctx.occurrences?.length ?? 1) > 1;
    const dragTracks = Array.isArray(p.ctx.tracks) && p.ctx.tracks.length > 0
      ? p.ctx.tracks
      : (d.track ? [d.track] : []);

    if (matched && matched === source) {
      const meta = matched.meta();
      if (isMulti && sourceIndices.length > 1) {
        if (meta.canReorder && meta.runBatch && d.slot >= 0 && d.slot <= meta.length && !isBlockMoveNoop(sourceIndices, d.slot)) {
          meta.runBatch(sourceIndices, d.slot);
          outcome = "reorder";
        }
      } else {
        const from = sourceIndices[0];
        const to = d.slot;
        if (meta.canReorder && from >= 0 && to !== from && to >= 0 && to < meta.length) {
          meta.run(from, to);
          outcome = "reorder";
        }
      }
    } else if (matched && matched !== source) {
      const sourceMeta = source.meta();
      const targetMeta = matched.meta();
      if (isMulti && sourceIndices.length > 1) {
        if (sourceMeta.runCrossBatch && d.slot >= 0 && d.slot <= targetMeta.length) {
          sourceMeta.runCrossBatch(sourceIndices, targetMeta.groupOffset ?? 0, d.slot);
          outcome = "reorder";
        }
      } else {
        const from = sourceIndices[0];
        if (sourceMeta.runCross && from >= 0 && d.slot >= 0 && d.slot <= targetMeta.length) {
          sourceMeta.runCross(from, targetMeta.groupOffset ?? 0, d.slot);
          outcome = "reorder";
        }
      }
    } else if (p.dropRow) {
      const pid = p.dropRow.dataset.pid;
      const target = library.find((pl) => pl.id === pid);
      const uris = dragTracks
        .filter((t) => t?.uri?.startsWith("spotify:track:") && !t.unavailable)
        .map((t) => t.uri);
      if (pid && pid !== d.sourcePlaylistId && isWritablePlaylist(target) && uris.length > 0) {
        commitToPlaylist(target, uris, p.dropRow);
        outcome = "playlist";
      }
    } else if (p.dropQueue) {
      const playable = dragTracks.filter(
        (t) => (t?.uri?.startsWith("spotify:track:") || t?.uri?.startsWith("spotify:episode:")) && !t.unavailable,
      );
      if (playable.length > 0) {
        commitToQueue(playable, p.ctx.queueSource ?? "", p.dropQueue);
        outcome = "queue";
      }
    }
  }

  Object.assign(d, {
    active: false, track: null, tracks: [], uri: "", count: 0, canDropPlaylist: false,
    sourcePlaylistId: null, sourceIndex: -1, sourceIndices: [], sourceListEl: null, listEl: null, slot: -1,
  });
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

async function commitToPlaylist(target, uris, rowEl) {
  try {
    for (let i = 0; i < uris.length; i += 100) {
      await api.addPlaylistTracks(target.id, uris.slice(i, i + 100));
    }
    if (rowEl?.isConnected) pulse(rowEl);
    promotePlaylist(target.id);
    api.touchPlaylistActivity(target.id).catch(() => {});
  } catch (reason) {
    ui.error = `Could not add to ${target.name}. ${reason instanceof Error ? reason.message : String(reason ?? "")}`.trim();
  }
}

function commitToQueue(tracks, context, targetEl) {
  const req = tracks.length > 1
    ? api.addQueueBatch(tracks, context)
    : api.addQueue(tracks[0], context);
  req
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

export function pulseRailTarget(rowEl) {
  if (rowEl?.isConnected) pulse(rowEl);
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
  const hint = ghostHintEl;
  ghostWrap = null;
  pillEl = null;
  ghostHintEl = null;
  ghostHintSig = "";
  if (hint) hint.classList.remove("visible");

  if (mode === "return" && originRect) {
    const flight = "220ms cubic-bezier(0.2, 0, 0, 1)";
    wrap.style.transition = `transform ${flight}, width ${flight}, opacity 220ms linear`;
    wrap.style.transform = `translate3d(${Math.round(originRect.left)}px, ${Math.round(originRect.top)}px, 0)`;
    wrap.style.width = `${Math.round(originRect.width)}px`;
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
