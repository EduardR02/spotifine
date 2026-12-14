<script module>
  export const SUBMENU_HOST = Symbol("submenu-host");

  /** Focus the first enabled menuitem belonging directly to `node`. */
  export function focusFirstMenuItem(node) {
    if (!node) return;
    const item = [...node.querySelectorAll('[role^="menuitem"]:not(:disabled)')]
      .find((el) => el.closest('[role="menu"]') === node);
    item?.focus({ preventScroll: true });
  }

  /** Viewport band below the sticky topbar where fixed popovers remain clickable. */
  export function popoverBand() {
    const bar = document.querySelector(".topbar");
    return {
      top: (bar ? bar.getBoundingClientRect().bottom : 0) + 8,
      bottom: window.innerHeight - 8,
    };
  }

  /** Pin an anchored popover below or above `rect` inside the topbar-aware band, returning `{ x, top, bottom, maxH }`. */
  export function placeAnchoredPopover(rect, desiredH, { width = 264, align = "end", minH = 132 } = {}) {
    const band = popoverBand();
    const roomBelow = band.bottom - (rect.bottom + 4);
    const roomAbove = rect.top - 4 - band.top;
    const x = align === "end"
      ? Math.max(8, Math.min(rect.right - width, window.innerWidth - width - 8))
      : Math.max(8, Math.min(rect.left, window.innerWidth - width - 8));
    if (roomBelow >= desiredH || roomBelow >= roomAbove) {
      return { x, top: Math.max(band.top, rect.bottom + 4), bottom: null, maxH: Math.max(minH, roomBelow) };
    }
    return { x, top: null, bottom: window.innerHeight - (rect.top - 4), maxH: Math.max(minH, roomAbove) };
  }

  /** Pin a cursor-anchored popover at `(clientX, clientY)` inside the topbar-aware band. */
  export function placePointPopover(clientX, clientY, desiredH, { width = 264, minH = 132 } = {}) {
    const band = popoverBand();
    const maxX = Math.max(8, window.innerWidth - width - 8);
    const x = clientX + width <= window.innerWidth - 8
      ? Math.max(8, clientX)
      : Math.max(8, Math.min(clientX - width, maxX));
    const y = Math.max(band.top, Math.min(band.bottom, clientY));
    const roomBelow = band.bottom - y;
    const roomAbove = y - band.top;
    if (roomBelow >= desiredH || roomBelow >= roomAbove) {
      return { x, top: y, bottom: null, maxH: Math.max(minH, roomBelow) };
    }
    return { x, top: null, bottom: window.innerHeight - y, maxH: Math.max(minH, roomAbove) };
  }

  /** Place a submenu beside its host `.menu`, flipping horizontally and vertically to stay in view. */
  export function placeSubmenuPopover(triggerEl, desiredH, { width = 220, preferLeft = false, minH = 132, respectTopbar = false } = {}) {
    const host = triggerEl.closest(".menu")?.getBoundingClientRect() ?? triggerEl.getBoundingClientRect();
    const row = triggerEl.getBoundingClientRect();
    const right = host.right + 4;
    const left = host.left - 4 - width;
    const x = preferLeft
      ? (left >= 8 ? left : Math.max(8, Math.min(right, window.innerWidth - width - 8)))
      : (right + width <= window.innerWidth - 8 ? right : Math.max(8, left));
    const topLimit = respectTopbar ? popoverBand().top : 8;
    const roomBelow = window.innerHeight - 8 - (row.top - 4);
    const roomAbove = row.bottom + 4 - topLimit;
    if (roomBelow >= desiredH || roomBelow >= roomAbove) {
      return { x, top: Math.max(topLimit, row.top - 4), bottom: null, maxH: Math.max(minH, roomBelow) };
    }
    return { x, top: null, bottom: window.innerHeight - (row.bottom + 4), maxH: Math.max(minH, roomAbove) };
  }
</script>

<script>
  import { setContext, untrack } from "svelte";
  import { createSubmenuHover } from "../lib/submenu-hover.js";

  /** Top-layer glass menu anchored to a trigger, point, or explicit placement. */
  let {
    anchor = null,
    at = null,
    returnTo = null,
    align = "start",
    side = "below",
    label = "",
    class: extra = "",
    placement = null,
    group = false,
    submenu = false,
    autofocus = true,
    submenus = null,
    onpointerenter = null,
    onpointerleave = null,
    element = $bindable(null),
    onclose,
    children,
  } = $props();

  const initialSubmenus = untrack(() => submenus);
  const ownSubmenus = untrack(() => (group && !submenu && !initialSubmenus ? createSubmenuHover() : null));
  const hoverController = $derived(submenus ?? ownSubmenus);
  if (ownSubmenus) setContext(SUBMENU_HOST, ownSubmenus);
  else if (initialSubmenus) setContext(SUBMENU_HOST, initialSubmenus);

  $effect(() => () => {
    ownSubmenus?.destroy();
  });

  const el = $derived(element);
  let left = $state(0);
  let top = $state(0);

  function close(returnFocus = false) {
    hoverController?.reset();
    const hadFocus = !!el?.contains(document.activeElement);
    const target = returnTo ?? anchor;
    // Hand focus back before onclose lets a virtualized host drop its anchor.
    if (returnFocus && hadFocus && target?.isConnected) target.focus({ preventScroll: true });
    onclose?.();
  }

  function place() {
    if (placement) return;
    const box = el.getBoundingClientRect();
    const w = box.width;
    const h = box.height;
    const gap = 6;
    const maxLeft = window.innerWidth - w - 8;
    const maxTop = window.innerHeight - h - 8;
    if (anchor) {
      const r = anchor.getBoundingClientRect();
      const x = align === "end" ? r.right - w : r.left;
      const below = r.bottom + gap;
      const above = r.top - gap - h;
      const y = side === "above"
        ? (above >= 8 ? above : below)
        : (below <= maxTop ? below : above >= 8 ? above : below);
      left = Math.max(8, Math.min(x, maxLeft));
      top = Math.max(8, Math.min(y, maxTop));
    } else if (at) {
      left = Math.max(8, Math.min(at.x, maxLeft));
      top = at.y + h > window.innerHeight - 8 ? Math.max(8, at.y - h) : at.y;
    }
  }

  function items() {
    return [...el.querySelectorAll('[role^="menuitem"]:not(:disabled)')]
      .filter((item) => item.closest('[role="menu"]') === el);
  }

  function rowGroups(list) {
    const groups = [];
    let currentSplit = null;
    for (const item of list) {
      const split = item.closest(".menu-split");
      if (split && split === currentSplit) {
        groups[groups.length - 1].push(item);
      } else {
        currentSplit = split;
        groups.push([item]);
      }
    }
    return groups;
  }

  $effect(() => {
    const node = el;
    if (!node) return;
    for (const item of node.querySelectorAll(".menu-item:not([role])")) item.setAttribute("role", "menuitem");
    node.showPopover();
    untrack(place);
    if (untrack(() => autofocus)) {
      queueMicrotask(() => {
        if (el === node && node.isConnected) items()[0]?.focus({ preventScroll: true });
      });
    }
    const trigger = untrack(() => anchor);
    const onDown = (event) => {
      if (node.contains(event.target) || trigger?.contains(event.target)) return;
      if (group && event.target.closest?.(".menu")) return;
      close();
    };
    const onScroll = (event) => {
      if (node.contains(event.target) || (group && event.target.closest?.(".menu"))) return;
      close();
    };
    const onResize = () => close();
    document.addEventListener("pointerdown", onDown, true);
    document.addEventListener("scroll", onScroll, true);
    window.addEventListener("resize", onResize);
    return () => {
      document.removeEventListener("pointerdown", onDown, true);
      document.removeEventListener("scroll", onScroll, true);
      window.removeEventListener("resize", onResize);
      if (node.isConnected) node.hidePopover();
    };
  });

  function onKeyDown(event) {
    if (event.target.closest?.('[role="menu"]') !== el && event.key !== "Tab") return;
    if (event.key === "Escape") {
      event.preventDefault();
      event.stopPropagation();
      close(true);
      return;
    }
    if (event.key === "Tab") {
      close();
      return;
    }
    if (event.defaultPrevented) return;
    if (event.key === "ArrowLeft" || event.key === "ArrowRight") {
      const split = document.activeElement?.closest?.(".menu-split");
      if (split && split.closest('[role="menu"]') === el) {
        const siblings = [...split.querySelectorAll('[role^="menuitem"]:not(:disabled)')];
        if (siblings.length < 2) return;
        const idx = siblings.indexOf(document.activeElement);
        if (idx < 0) return;
        event.preventDefault();
        event.stopPropagation();
        const next = event.key === "ArrowRight"
          ? (idx + 1) % siblings.length
          : (idx - 1 + siblings.length) % siblings.length;
        siblings[next]?.focus();
        return;
      }
      if (submenu && event.key === "ArrowLeft") {
        event.preventDefault();
        event.stopPropagation();
        close(true);
      }
      return;
    }
    if (!["ArrowDown", "ArrowUp", "Home", "End"].includes(event.key)) return;
    hoverController?.close();
    event.preventDefault();
    event.stopPropagation();
    const list = items();
    if (!list.length) return;
    if (event.key === "Home") { list[0]?.focus(); return; }
    if (event.key === "End") { list[list.length - 1]?.focus(); return; }
    const groups = rowGroups(list);
    const active = document.activeElement;
    const rowIdx = groups.findIndex((row) => row.includes(active));
    const nextRow = event.key === "ArrowDown"
      ? (rowIdx + 1) % groups.length
      : (rowIdx <= 0 ? groups.length - 1 : rowIdx - 1);
    groups[nextRow]?.[0]?.focus();
  }

  function onMenuPointerOver(event) {
    if (!hoverController || event.pointerType === "touch") return;
    if (event.target.closest?.('[role="menu"]') !== el) return;
    const item = event.target.closest?.('[role^="menuitem"], .menu-item');
    if (!item || item.closest?.('[role="menu"]') !== el) return;
    if (item.getAttribute("aria-haspopup") === "menu") return;
    hoverController.enterSibling(event);
  }

  function onMenuPointerMove(event) {
    if (!hoverController || !hoverController.activeId || event.pointerType === "touch") return;
    if (event.target.closest?.('[role="menu"]') !== el) return;
    const item = event.target.closest?.('[role^="menuitem"], .menu-item');
    if (item?.getAttribute("aria-haspopup") === "menu") return;
    hoverController.moveInParent(event);
  }

  function onMenuPointerDown(event) {
    if (!hoverController || !hoverController.activeId) return;
    if (event.target.closest?.('[role="menu"]') !== el) return;
    const item = event.target.closest?.('[role^="menuitem"], .menu-item');
    if (item?.getAttribute("aria-haspopup") === "menu") return;
    hoverController.close();
  }
</script>

<div
  class="menu glass-overlay {extra}"
  popover="manual"
  role="menu"
  tabindex="-1"
  aria-label={label || undefined}
  bind:this={element}
  style:left="{placement ? placement.x : left}px"
  style:top={placement ? (placement.top === null ? null : `${placement.top}px`) : `${top}px`}
  style:bottom={placement?.bottom == null ? null : `${placement.bottom}px`}
  onkeydown={onKeyDown}
  onpointerdown={onMenuPointerDown}
  onpointerover={onMenuPointerOver}
  onpointermove={onMenuPointerMove}
  onpointerenter={onpointerenter}
  onpointerleave={onpointerleave}
>
  {@render children?.(close)}
</div>

<style>
  .menu {
    position: fixed;
    inset: auto;
    margin: 0;
    max-width: min(320px, calc(100vw - 16px));
  }
</style>
