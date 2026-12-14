import { session } from "./state.svelte.js";

/*
 * The rail's own arrangement, per account, in localStorage: which rows are
 * pinned to the top, which folders are shut, and any user-defined sidebar
 * order. All are preferences about how this app lays out a library, not facts
 * about the library, so they are kept here rather than written back to Spotify.
 */
export const pins = $state({ account: null, ids: [], folders: [], order: [] });
const LIKED = "liked";

function isValidOrderKey(key) {
  if (typeof key !== "string" || key.length > 265) return false;
  if (key.startsWith("playlist:")) return key.length > 9;
  if (key.startsWith("folder:")) return key.length > 7;
  return false;
}

export function railEntryKey(entry) {
  if (!entry) return "";
  if (typeof entry.key === "string" && isValidOrderKey(entry.key)) return entry.key;
  if (entry.kind === "folder" && entry.id) return `folder:${entry.id}`;
  if (entry.kind === "playlist") {
    const id = entry.playlist?.id ?? entry.id;
    return id ? `playlist:${id}` : "";
  }
  return "";
}

function read(key) {
  try {
    const value = localStorage.getItem(key);
    return value === null ? null : JSON.parse(value);
  } catch {
    return null;
  }
}

function write(key, value) {
  try { localStorage.setItem(key, JSON.stringify(value)); }
  catch { /* Storage may be disabled; the arrangement stays session-local. */ }
}

export function loadPins(account = session.username) {
  if (pins.account === account) return;
  pins.account = account || null;
  pins.ids = [];
  pins.folders = [];
  pins.order = [];
  if (!account) return;
  const stored = read(`sr.library-pins:${account}`);
  if (stored === null) pins.ids = [LIKED];
  else if (Array.isArray(stored)) {
    pins.ids = [...new Set(stored.filter((id) => typeof id === "string" && (id === LIKED || /^[A-Za-z0-9]{22}$/.test(id))))];
  }
  const folders = read(`sr.library-folders:${account}`);
  if (Array.isArray(folders)) {
    pins.folders = [...new Set(folders.filter((id) => typeof id === "string" && id.length > 0 && id.length <= 256))];
  }
  const order = read(`sr.library-order:${account}`);
  if (Array.isArray(order)) {
    pins.order = [...new Set(order.filter(isValidOrderKey))];
  }
}

export function isPinned(id) {
  return !!pins.account && pins.ids.includes(id);
}

export function togglePin(id) {
  loadPins();
  if (!pins.account || !id) return;
  pins.ids = isPinned(id) ? pins.ids.filter((item) => item !== id) : [...pins.ids, id];
  write(`sr.library-pins:${pins.account}`, pins.ids);
}

export function isCollapsed(id) {
  return !!pins.account && pins.folders.includes(id);
}

export function toggleFolder(id) {
  loadPins();
  if (!pins.account || !id) return;
  pins.folders = isCollapsed(id) ? pins.folders.filter((item) => item !== id) : [...pins.folders, id];
  write(`sr.library-folders:${pins.account}`, pins.folders);
}

/** Opens a folder if it is shut — it is where a new folder is being named —
    which also forgets a deleted folder's state, since open is the default. */
export function openFolder(id) {
  if (isCollapsed(id)) toggleFolder(id);
}

export function setCustomOrder(keys) {
  loadPins();
  if (!pins.account) return;
  pins.order = [...new Set((Array.isArray(keys) ? keys : []).filter(isValidOrderKey))];
  write(`sr.library-order:${pins.account}`, pins.order);
}

export function resetCustomOrder() {
  loadPins();
  if (!pins.account || !pins.order.length) return;
  pins.order = [];
  write(`sr.library-order:${pins.account}`, pins.order);
}

/** Reorders pinned playlists within `pins.ids` (and mirrors in `pins.order` if active). */
export function reorderPins(fromId, toId, place = "before") {
  loadPins();
  if (!pins.account || !fromId || !toId || fromId === toId) return false;
  const fromIdx = pins.ids.indexOf(fromId);
  const toIdx = pins.ids.indexOf(toId);
  if (fromIdx < 0 || toIdx < 0) return false;
  const next = pins.ids.filter((id) => id !== fromId);
  const targetIdx = next.indexOf(toId);
  const insertAt = place === "after" ? targetIdx + 1 : targetIdx;
  next.splice(insertAt, 0, fromId);
  const changed = next.some((id, i) => id !== pins.ids[i]);
  if (!changed) return false;
  pins.ids = next;
  write(`sr.library-pins:${pins.account}`, pins.ids);

  if (pins.order.length > 0 && fromId !== LIKED && toId !== LIKED) {
    const fromKey = `playlist:${fromId}`;
    const toKey = `playlist:${toId}`;
    if (isValidOrderKey(fromKey) && isValidOrderKey(toKey)) {
      const order = pins.order.filter((key) => key !== fromKey);
      const orderTargetIdx = order.indexOf(toKey);
      if (orderTargetIdx >= 0) {
        order.splice(place === "after" ? orderTargetIdx + 1 : orderTargetIdx, 0, fromKey);
        pins.order = order;
        write(`sr.library-order:${pins.account}`, pins.order);
      }
    }
  }
  return true;
}

/**
 * Snapshots the current visible rail order (preserving hidden keys inside
 * collapsed folders), moves `draggedKey` before/after `targetKey`, and persists.
 */
export function reorderRailItem(entries, draggedKey, targetKey, position = "before", _targetParent = null) {
  loadPins();
  if (!pins.account || !isValidOrderKey(draggedKey) || !isValidOrderKey(targetKey) || draggedKey === targetKey) {
    return false;
  }
  const visible = [];
  const visibleSet = new Set();
  for (const entry of entries ?? []) {
    const key = railEntryKey(entry);
    if (isValidOrderKey(key) && !visibleSet.has(key)) {
      visibleSet.add(key);
      visible.push(key);
    }
  }
  // Preserve keys that are currently hidden (e.g. inside collapsed folders) anchored near their predecessor.
  let base = visible;
  if (pins.order.length > 0) {
    const hiddenByPrev = new Map();
    const leading = [];
    let lastVisible = null;
    for (const key of pins.order) {
      if (!isValidOrderKey(key)) continue;
      if (visibleSet.has(key)) {
        lastVisible = key;
      } else if (lastVisible !== null) {
        let bucket = hiddenByPrev.get(lastVisible);
        if (!bucket) hiddenByPrev.set(lastVisible, bucket = []);
        bucket.push(key);
      } else {
        leading.push(key);
      }
    }
    base = [...leading];
    for (const key of visible) {
      base.push(key);
      const attached = hiddenByPrev.get(key);
      if (attached) base.push(...attached);
    }
  }

  const next = base.filter((key) => key !== draggedKey);
  const targetIdx = next.indexOf(targetKey);
  if (targetIdx < 0) return false;
  const insertAt = position === "after" ? targetIdx + 1 : targetIdx;
  next.splice(insertAt, 0, draggedKey);
  pins.order = next;
  write(`sr.library-order:${pins.account}`, pins.order);
  return true;
}
