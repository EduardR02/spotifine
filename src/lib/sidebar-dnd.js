/* Pure hit-zone disambiguation for sidebar playlist & folder drag-and-drop. */
import { findFolder } from "./library-tree.js";

export const HYSTERESIS_PX = 2;
export const PLAYLIST_EDGE_RATIO = 0.28;
export const PLAYLIST_MERGE_ONLY_EDGE = 0.20;
export const FOLDER_EDGE_RATIO = 0.25;

/** True when `candidateFolderId` is `ancestorFolderId` or nested anywhere inside it. */
export function isFolderOrDescendant(tree, ancestorFolderId, candidateFolderId) {
  if (!ancestorFolderId || !candidateFolderId) return false;
  if (ancestorFolderId === candidateFolderId) return true;
  const folder = findFolder(tree, ancestorFolderId);
  return !!(folder && findFolder(folder.children, candidateFolderId));
}

/** True if dropping `dragged` at `(targetKey, position)` inside `(targetParent, targetPinned)` leaves order unchanged. */
export function isRailReorderNoop(entries, dragged, targetKey, position, targetParent, targetPinned) {
  if (!dragged || !targetKey) return true;
  if (dragged.key === targetKey) return true;
  if (dragged.pinned !== targetPinned) return false;
  if ((dragged.parent ?? null) !== (targetParent ?? null)) return false;

  const siblings = [];
  for (const entry of entries ?? []) {
    if (entry.kind !== "playlist" && entry.kind !== "folder") continue;
    const isPin = entry.kind === "playlist" && !!entry.pinned;
    if (isPin !== targetPinned) continue;
    if ((entry.parent ?? null) !== (targetParent ?? null)) continue;
    siblings.push(entry.key);
  }
  const fromIdx = siblings.indexOf(dragged.key);
  const toIdx = siblings.indexOf(targetKey);
  if (fromIdx < 0 || toIdx < 0) return false;
  return position === "before" ? fromIdx === toIdx - 1 : fromIdx === toIdx + 1;
}

/** Value equality for rail drag targets so rAF hit-testing avoids reactive churn. */
export function sameRailTarget(a, b) {
  if (a === b) return true;
  if (!a || !b || a.kind !== b.kind) return false;
  if (a.kind === "merge") return a.playlistId === b.playlistId;
  if (a.kind === "folder") return a.folderId === b.folderId;
  if (a.kind === "reorder") {
    return a.key === b.key
      && a.position === b.position
      && a.parent === b.parent
      && a.depth === b.depth
      && a.pinned === b.pinned
      && a.hoverKey === b.hoverKey
      && a.hoverPosition === b.hoverPosition
      && a.atEnd === b.atEnd;
  }
  return false;
}

/**
 * Resolves a sidebar drag target with clear zone separation and 2px hysteresis:
 * - Writable playlist (same pin band): top 28% reorder before, center 44% merge, bottom 28% reorder after
 * - Writable playlist (different pin band or filtered): center 60% merge only
 * - Non-writable playlist (or dragged folder over playlist): top 50% / bottom 50% reorder
 * - Folder heading: top 25% reorder before, center 50% move into folder, bottom 25% reorder after (or first inside if expanded)
 * - Empty space below list: move out to top level if inside a folder, or reorder to end if already top-level
 */
export function resolveRailTarget(dragged, pointerY, hit, ctx = {}) {
  if (!dragged || !hit) return undefined;
  const {
    filtered = false,
    canMoveIntoFolder = () => false,
    isInsideDraggedFolder = () => false,
    isReorderNoop = () => false,
    lastTarget = undefined,
    lastTopLevelKey = null,
    lastTopLevelBottomY = 0,
  } = ctx;

  if (hit.kind === "liked") return undefined;

  if (hit.kind === "empty") {
    if (filtered || dragged.pinned) return undefined;
    if ((dragged.parent ?? null) !== null) {
      return canMoveIntoFolder(null) ? { kind: "folder", folderId: null, folderName: "" } : undefined;
    }
    if (lastTopLevelKey && lastTopLevelKey !== dragged.key && !isReorderNoop(lastTopLevelKey, "after", null, false)) {
      return {
        kind: "reorder",
        key: lastTopLevelKey,
        position: "after",
        parent: null,
        depth: 0,
        pinned: false,
        y: lastTopLevelBottomY,
        hoverKey: lastTopLevelKey,
        hoverPosition: "after",
        atEnd: true,
      };
    }
    return undefined;
  }

  const rect = hit.rect;
  if (!rect || !(rect.height > 0)) return undefined;
  const ratio = (pointerY - rect.top) / rect.height;
  const hyst = HYSTERESIS_PX / rect.height;

  if (hit.kind === "playlist") {
    if (dragged.kind === "playlist" && dragged.id === hit.id) return undefined;
    if (dragged.kind === "folder" && hit.parent && isInsideDraggedFolder(hit.parent)) return undefined;

    const canMerge = dragged.kind === "playlist" && dragged.canMerge !== false && !!hit.writable && hit.id !== dragged.id;
    const canReorder = !filtered && dragged.pinned === !!hit.pinned && (dragged.kind !== "folder" || !hit.pinned);

    if (!canMerge && !canReorder) return undefined;

    if (canMerge && canReorder) {
      let zone;
      if (lastTarget?.kind === "merge" && lastTarget.playlistId === hit.id) {
        zone = ratio < PLAYLIST_EDGE_RATIO - hyst ? "before"
          : ratio > 1 - PLAYLIST_EDGE_RATIO + hyst ? "after"
          : "merge";
      } else if (lastTarget?.kind === "reorder" && lastTarget.hoverKey === hit.key && lastTarget.hoverPosition === "before") {
        zone = ratio < PLAYLIST_EDGE_RATIO + hyst ? "before"
          : ratio > 1 - PLAYLIST_EDGE_RATIO ? "after"
          : "merge";
      } else if (lastTarget?.kind === "reorder" && lastTarget.hoverKey === hit.key && lastTarget.hoverPosition === "after") {
        zone = ratio > 1 - PLAYLIST_EDGE_RATIO - hyst ? "after"
          : ratio < PLAYLIST_EDGE_RATIO ? "before"
          : "merge";
      } else {
        zone = ratio < PLAYLIST_EDGE_RATIO ? "before"
          : ratio > 1 - PLAYLIST_EDGE_RATIO ? "after"
          : "merge";
      }

      if (zone === "merge") {
        return { kind: "merge", playlistId: hit.id, playlistName: hit.name };
      }
      if (isReorderNoop(hit.key, zone, hit.parent ?? null, !!hit.pinned)) return undefined;
      return {
        kind: "reorder",
        key: hit.key,
        position: zone,
        parent: hit.parent ?? null,
        depth: hit.depth ?? 0,
        pinned: !!hit.pinned,
        y: zone === "before" ? rect.top : rect.bottom,
        hoverKey: hit.key,
        hoverPosition: zone,
        atEnd: false,
      };
    }

    if (canMerge && !canReorder) {
      const margin = lastTarget?.kind === "merge" && lastTarget.playlistId === hit.id
        ? PLAYLIST_MERGE_ONLY_EDGE - hyst
        : PLAYLIST_MERGE_ONLY_EDGE;
      if (ratio >= margin && ratio <= 1 - margin) {
        return { kind: "merge", playlistId: hit.id, playlistName: hit.name };
      }
      return undefined;
    }

    // Reorder-only (non-writable target playlist or dragged folder over unpinned playlist): 50/50 split.
    let position;
    if (lastTarget?.kind === "reorder" && lastTarget.hoverKey === hit.key) {
      if (lastTarget.hoverPosition === "before") position = ratio < 0.5 + hyst ? "before" : "after";
      else position = ratio > 0.5 - hyst ? "after" : "before";
    } else {
      position = ratio < 0.5 ? "before" : "after";
    }
    if (isReorderNoop(hit.key, position, hit.parent ?? null, !!hit.pinned)) return undefined;
    return {
      kind: "reorder",
      key: hit.key,
      position,
      parent: hit.parent ?? null,
      depth: hit.depth ?? 0,
      pinned: !!hit.pinned,
      y: position === "before" ? rect.top : rect.bottom,
      hoverKey: hit.key,
      hoverPosition: position,
      atEnd: false,
    };
  }

  if (hit.kind === "folder") {
    if (filtered || dragged.pinned) return undefined;
    if (dragged.kind === "folder" && (dragged.id === hit.id || isInsideDraggedFolder(hit.id))) return undefined;

    let zone;
    if (lastTarget?.kind === "folder" && lastTarget.folderId === hit.id) {
      zone = ratio < FOLDER_EDGE_RATIO - hyst ? "before"
        : ratio > 1 - FOLDER_EDGE_RATIO + hyst ? "after"
        : "folder";
    } else if (lastTarget?.kind === "reorder" && lastTarget.hoverKey === hit.key && lastTarget.hoverPosition === "before") {
      zone = ratio < FOLDER_EDGE_RATIO + hyst ? "before"
        : ratio > 1 - FOLDER_EDGE_RATIO ? "after"
        : "folder";
    } else if (lastTarget?.kind === "reorder" && lastTarget.hoverKey === hit.key && lastTarget.hoverPosition === "after") {
      zone = ratio > 1 - FOLDER_EDGE_RATIO - hyst ? "after"
        : ratio < FOLDER_EDGE_RATIO ? "before"
        : "folder";
    } else {
      zone = ratio < FOLDER_EDGE_RATIO ? "before"
        : ratio > 1 - FOLDER_EDGE_RATIO ? "after"
        : "folder";
    }

    if (zone === "folder") {
      return canMoveIntoFolder(hit.id)
        ? { kind: "folder", folderId: hit.id, folderName: hit.name }
        : undefined;
    }

    if (zone === "before") {
      if (isReorderNoop(hit.key, "before", hit.parent ?? null, false)) return undefined;
      return {
        kind: "reorder",
        key: hit.key,
        position: "before",
        parent: hit.parent ?? null,
        depth: hit.depth ?? 0,
        pinned: false,
        y: rect.top,
        hoverKey: hit.key,
        hoverPosition: "before",
        atEnd: false,
      };
    }

    // Bottom 25% of a folder heading:
    // - Expanded non-empty folder -> visually right above its first child, so insert first inside.
    // - Collapsed or empty folder -> visually right below the folder, so insert after folder at folder's parent.
    if (!hit.collapsed && hit.count > 0 && hit.firstChildKey) {
      if (isReorderNoop(hit.firstChildKey, "before", hit.id, false)) return undefined;
      return {
        kind: "reorder",
        key: hit.firstChildKey,
        position: "before",
        parent: hit.id,
        depth: (hit.depth ?? 0) + 1,
        pinned: false,
        y: rect.bottom,
        hoverKey: hit.key,
        hoverPosition: "after",
        atEnd: false,
      };
    }

    if (isReorderNoop(hit.key, "after", hit.parent ?? null, false)) return undefined;
    return {
      kind: "reorder",
      key: hit.key,
      position: "after",
      parent: hit.parent ?? null,
      depth: hit.depth ?? 0,
      pinned: false,
      y: rect.bottom,
      hoverKey: hit.key,
      hoverPosition: "after",
      atEnd: false,
    };
  }

  return undefined;
}
