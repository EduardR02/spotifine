/** Svelte action (`use:scrollbar`) attaching a zero-gutter overlay scrollbar sibling. */
export function scrollbar(node, options = {}) {
  const IDLE_MS = 1100;
  const MIN_THUMB = 28;
  const PAD = 3;

  let insetTop = options.top ?? 0;
  let insetBottom = options.bottom ?? 0;

  const track = document.createElement("div");
  track.className = "sb";
  track.setAttribute("aria-hidden", "true");
  const thumb = document.createElement("div");
  thumb.className = "sb-thumb";
  track.append(thumb);
  node.after(track);

  let range = 0, travel = 0, shown = false, hasFoot = false, held = false;
  let wokeAt = 0, timer = 0, edge = Infinity;

  function measure() {
    const viewH = node.clientHeight;
    const scrollH = node.scrollHeight;
    const offTop = node.offsetTop;
    const offLeft = node.offsetLeft;
    const offWidth = node.offsetWidth;
    const top = node.scrollTop;
    edge = node.getBoundingClientRect().right;

    range = Math.max(0, scrollH - viewH);
    const trackH = Math.max(0, viewH - insetTop - insetBottom);
    const thumbH = range > 0 ? Math.max(MIN_THUMB, Math.round((trackH * viewH) / (range + viewH))) : 0;
    travel = Math.max(0, trackH - thumbH - PAD * 2);

    track.style.top = `${offTop + insetTop}px`;
    track.style.left = `${offLeft + offWidth - 12}px`;
    track.style.height = `${trackH}px`;
    thumb.style.height = `${thumbH}px`;
    track.classList.toggle("none", range <= 0);
    place(top);
  }

  function place(top = node.scrollTop) {
    const y = PAD + (range > 0 ? (Math.min(top, range) / range) * travel : 0);
    thumb.style.transform = `translate3d(0, ${y}px, 0)`;
    const foot = range > 0 && top < range - 1;
    if (foot !== hasFoot) {
      hasFoot = foot;
      node.classList.toggle("foot-melt", foot);
    }
  }

  function show(on) {
    if (shown === on) return;
    shown = on;
    track.classList.toggle("on", on);
  }

  function idle() {
    const left = IDLE_MS - (performance.now() - wokeAt);
    if (left > 16) { timer = setTimeout(idle, left); return; }
    timer = 0;
    if (!held) show(false);
  }

  function wake() {
    if (range <= 0) return;
    wokeAt = performance.now();
    show(true);
    if (!timer) timer = setTimeout(idle, IDLE_MS);
  }

  function onScroll() { place(); wake(); }
  function onPoint(event) { if (event.clientX > edge - 48) wake(); }

  let dragFrom = 0, dragTop = 0;
  function onDown(event) {
    if (event.button !== 0 || !shown) return;
    event.preventDefault();
    thumb.setPointerCapture(event.pointerId);
    held = true;
    track.classList.add("drag");
    dragFrom = event.clientY;
    dragTop = node.scrollTop;
  }
  function onMove(event) {
    if (!track.classList.contains("drag") || travel <= 0) return;
    node.scrollTop = dragTop + ((event.clientY - dragFrom) * range) / travel;
  }
  function onUp(event) {
    if (!track.classList.contains("drag")) return;
    thumb.releasePointerCapture?.(event.pointerId);
    track.classList.remove("drag");
    held = thumb.matches(":hover");
    wake();
  }
  function onEnter() { held = true; wake(); }
  function onLeave() { if (!track.classList.contains("drag")) { held = false; wake(); } }
  function onWheel(event) { node.scrollBy({ top: event.deltaY, left: 0, behavior: "instant" }); }

  const watched = new Set();
  const resize = new ResizeObserver(measure);
  function watchChildren() {
    for (const child of watched) {
      if (child.parentNode !== node) { watched.delete(child); resize.unobserve(child); }
    }
    for (const child of node.children) {
      if (!watched.has(child)) { watched.add(child); resize.observe(child); }
    }
  }
  const mutations = new MutationObserver(() => { watchChildren(); measure(); });
  const onWindowResize = () => { edge = node.getBoundingClientRect().right; };

  resize.observe(node);
  watchChildren();
  mutations.observe(node, { childList: true });
  window.addEventListener("resize", onWindowResize, { passive: true });
  node.addEventListener("scroll", onScroll, { passive: true });
  node.addEventListener("pointermove", onPoint, { passive: true });
  thumb.addEventListener("pointerdown", onDown);
  thumb.addEventListener("pointermove", onMove, { passive: true });
  thumb.addEventListener("pointerup", onUp);
  thumb.addEventListener("pointercancel", onUp);
  thumb.addEventListener("pointerenter", onEnter, { passive: true });
  thumb.addEventListener("pointerleave", onLeave, { passive: true });
  thumb.addEventListener("wheel", onWheel, { passive: true });

  return {
    update(next = {}) {
      insetTop = next.top ?? 0;
      insetBottom = next.bottom ?? 0;
      measure();
    },
    destroy() {
      clearTimeout(timer);
      resize.disconnect();
      mutations.disconnect();
      window.removeEventListener("resize", onWindowResize);
      node.removeEventListener("scroll", onScroll);
      node.removeEventListener("pointermove", onPoint);
      node.classList.remove("foot-melt");
      track.remove();
    },
  };
}
