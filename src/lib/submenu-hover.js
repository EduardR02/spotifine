export const SUBMENU_OPEN_DELAY = 0;
export const SUBMENU_SWITCH_DELAY = 55;
export const SUBMENU_CLOSE_DELAY = 165;
const CORRIDOR_PAD = 12;

function cross(ax, ay, bx, by, px, py) {
  return (bx - ax) * (py - ay) - (by - ay) * (px - ax);
}

function pointInTriangle(p, a, b, c) {
  const d1 = cross(a.x, a.y, b.x, b.y, p.x, p.y);
  const d2 = cross(b.x, b.y, c.x, c.y, p.x, p.y);
  const d3 = cross(c.x, c.y, a.x, a.y, p.x, p.y);
  const hasNeg = d1 < 0 || d2 < 0 || d3 < 0;
  const hasPos = d1 > 0 || d2 > 0 || d3 > 0;
  return !(hasNeg && hasPos);
}

/**
 * Returns the near vertical edge X of `rect` relative to `origin.x`, or `null`
 * if `origin.x` already falls inside `rect`'s horizontal span.
 */
export function submenuNearEdge(origin, rect) {
  if (!origin || !rect) return null;
  if (rect.left >= origin.x) return rect.left;
  if (rect.right <= origin.x) return rect.right;
  return null;
}

/**
 * Checks whether `point` lies inside the aim triangle from `origin` to the
 * near edge of `rect` (padded vertically by `pad`).
 */
export function isInSafeCorridor(origin, point, rect, pad = CORRIDOR_PAD) {
  if (!origin || !point || !rect) return false;
  const edgeX = submenuNearEdge(origin, rect);
  if (edgeX === null) return false;
  const topCorner = { x: edgeX, y: rect.top - pad };
  const bottomCorner = { x: edgeX, y: rect.bottom + pad };
  return pointInTriangle(point, origin, topCorner, bottomCorner);
}

function eventPoint(event) {
  if (!event || typeof event.clientX !== "number" || typeof event.clientY !== "number") return null;
  return { x: event.clientX, y: event.clientY };
}

function isTouch(event) {
  return event?.pointerType === "touch";
}

/**
 * Reusable hover/click/keyboard controller for context-menu submenus.
 *
 * Submenus can be driven via top-level callbacks (`onOpen`, `onClose`,
 * `onFocus`, `getSubmenuRect`) or dynamically registered via `register(id, entry)`
 * when a submenu lives in a child component (e.g. MoveToFolder).
 */
export function createSubmenuHover({
  onOpen = null,
  onClose = null,
  onFocus = null,
  getSubmenuRect = null,
  openDelay = SUBMENU_OPEN_DELAY,
  switchDelay = SUBMENU_SWITCH_DELAY,
  closeDelay = SUBMENU_CLOSE_DELAY,
  setTimer = (fn, ms) => setTimeout(fn, ms),
  clearTimer = (id) => clearTimeout(id),
} = {}) {
  const entries = new Map();
  let activeId = null;
  let openTimer = null;
  let pendingOpenId = null;
  let pendingTrigger = null;
  let closeTimer = null;
  let insideSubmenu = false;
  let exitPoint = null;
  let bestCorridorDist = Infinity;

  function cancelOpenTimer() {
    if (openTimer !== null) {
      clearTimer(openTimer);
      openTimer = null;
    }
    pendingOpenId = null;
    pendingTrigger = null;
  }

  function cancelCloseTimer() {
    if (closeTimer !== null) {
      clearTimer(closeTimer);
      closeTimer = null;
    }
    exitPoint = null;
    bestCorridorDist = Infinity;
  }

  function clearAllTimers() {
    cancelOpenTimer();
    cancelCloseTimer();
  }

  function invokeClose(id) {
    const entry = entries.get(id);
    if (entry?.close) entry.close();
    else onClose?.(id);
  }

  function invokeOpen(id, details) {
    const entry = entries.get(id);
    if (entry?.open) return entry.open(details);
    return onOpen?.(id, details);
  }

  function invokeFocus(id) {
    const entry = entries.get(id);
    if (entry?.focus) entry.focus();
    else onFocus?.(id);
  }

  function rectFor(id) {
    const entry = entries.get(id);
    if (entry?.getRect) return entry.getRect();
    return getSubmenuRect?.(id) ?? null;
  }

  function commitOpen(id, { focus = false, trigger = null } = {}) {
    cancelOpenTimer();
    cancelCloseTimer();
    if (activeId === id) {
      if (focus) invokeFocus(id);
      return;
    }
    if (activeId !== null) {
      const prev = activeId;
      activeId = null;
      insideSubmenu = false;
      invokeClose(prev);
    }
    const opened = invokeOpen(id, { focus, trigger });
    if (opened !== false) {
      activeId = id;
      insideSubmenu = false;
    }
  }

  function startCloseTimer() {
    if (closeTimer !== null) {
      clearTimer(closeTimer);
      closeTimer = null;
    }
    closeTimer = setTimer(() => {
      closeTimer = null;
      exitPoint = null;
      bestCorridorDist = Infinity;
      if (activeId === null || insideSubmenu) return;
      const prev = activeId;
      activeId = null;
      invokeClose(prev);
    }, closeDelay);
  }

  function scheduleClose(origin = null) {
    if (activeId === null) return;
    if (origin) {
      exitPoint = origin;
      const rect = rectFor(activeId);
      const edgeX = submenuNearEdge(origin, rect);
      bestCorridorDist = edgeX !== null ? Math.abs(edgeX - origin.x) : Infinity;
    }
    startCloseTimer();
  }

  function startOpenTimer(id, trigger, delay) {
    pendingOpenId = id;
    pendingTrigger = trigger;
    openTimer = setTimer(() => {
      const targetId = pendingOpenId;
      const targetTrigger = pendingTrigger;
      openTimer = null;
      pendingOpenId = null;
      pendingTrigger = null;
      if (targetId !== null) commitOpen(targetId, { focus: false, trigger: targetTrigger });
    }, delay);
  }

  function maybeExtendCorridor(event) {
    if (activeId === null || insideSubmenu || closeTimer === null || !exitPoint) return false;
    const pt = eventPoint(event);
    const rect = rectFor(activeId);
    if (!pt || !rect) return false;
    const edgeX = submenuNearEdge(exitPoint, rect);
    if (edgeX === null) return false;
    const dist = Math.abs(edgeX - pt.x);
    if (dist < bestCorridorDist && isInSafeCorridor(exitPoint, pt, rect)) {
      bestCorridorDist = dist;
      startCloseTimer();
      // Keep a diagonal sweep across another trigger from hijacking the active submenu mid-transit.
      if (openTimer !== null && pendingOpenId !== null) {
        const targetId = pendingOpenId;
        const targetTrigger = pendingTrigger;
        clearTimer(openTimer);
        openTimer = null;
        startOpenTimer(targetId, targetTrigger, switchDelay);
      }
      return true;
    }
    return false;
  }

  return {
    get activeId() {
      return activeId;
    },

    register(id, entry) {
      entries.set(id, entry);
      return () => {
        if (entries.get(id) === entry) entries.delete(id);
        if (activeId === id) {
          clearAllTimers();
          activeId = null;
          insideSubmenu = false;
        } else if (pendingOpenId === id) {
          cancelOpenTimer();
        }
      };
    },

    enterTrigger(id, event, trigger = event?.currentTarget ?? null) {
      if (isTouch(event)) return;
      if (activeId === id) {
        cancelCloseTimer();
        cancelOpenTimer();
        return;
      }
      cancelOpenTimer();
      const delay = activeId !== null ? switchDelay : openDelay;
      if (delay <= 0) {
        commitOpen(id, { focus: false, trigger });
        return;
      }
      startOpenTimer(id, trigger, delay);
    },

    leaveTrigger(id, event) {
      if (isTouch(event)) return;
      if (pendingOpenId === id) cancelOpenTimer();
      if (activeId === id && !insideSubmenu) {
        scheduleClose(eventPoint(event));
      }
    },

    enterSubmenu(id, event) {
      if (isTouch(event)) return;
      if (activeId !== id) return;
      insideSubmenu = true;
      clearAllTimers();
    },

    leaveSubmenu(id, event) {
      if (isTouch(event)) return;
      if (activeId !== id) return;
      insideSubmenu = false;
    },

    enterSibling(event) {
      if (isTouch(event)) return;
      cancelOpenTimer();
      if (activeId === null || insideSubmenu) return;
      if (closeTimer === null) {
        scheduleClose(null);
      } else {
        maybeExtendCorridor(event);
      }
    },

    moveInParent(event) {
      if (isTouch(event)) return;
      maybeExtendCorridor(event);
    },

    openClick(id, trigger = null) {
      commitOpen(id, { focus: true, trigger });
    },

    openKeyboard(id, trigger = null) {
      commitOpen(id, { focus: true, trigger });
    },

    onTriggerKeyDown(id, event, trigger = event?.currentTarget ?? null) {
      if (event.key === "ArrowRight") {
        event.preventDefault();
        event.stopPropagation();
        commitOpen(id, { focus: true, trigger });
      }
    },

    close(id = null) {
      if (id !== null && activeId !== id) {
        if (pendingOpenId === id) cancelOpenTimer();
        return;
      }
      clearAllTimers();
      insideSubmenu = false;
      if (activeId !== null) {
        const prev = activeId;
        activeId = null;
        invokeClose(prev);
      }
    },

    /** Sync controller state when a submenu closes externally (e.g., Escape/ArrowLeft). */
    notifyClosed(id) {
      if (pendingOpenId === id) cancelOpenTimer();
      if (activeId === id) {
        clearAllTimers();
        activeId = null;
        insideSubmenu = false;
      }
    },

    /** Clear all timers and internal state without invoking onClose (use on menu close / unmount). */
    reset() {
      clearAllTimers();
      activeId = null;
      insideSubmenu = false;
    },

    destroy() {
      clearAllTimers();
      activeId = null;
      insideSubmenu = false;
      entries.clear();
    },
  };
}
