/** Single window listener updating pointer-light X offset (`data-px` / `--px`) on hovered rows. */
const BY_ATTR = globalThis.CSS?.supports?.("background-position-x", "attr(data-px px)") ?? false;
const ROWS = ".nav-item, .lib-row, .tl-row, .ep-row, .hi-main, .np-next, .menu-item, .p-saved-row";
const GAP = 32;

export function watchPool() {
  const fine = window.matchMedia("(pointer: fine)");
  const still = window.matchMedia("(prefers-reduced-motion: reduce)");
  let row = null, left = 0, written = NaN, wanted = 0, due = 0, timer = 0;

  const write = () => {
    timer = 0;
    if (!row || wanted === written) return;
    due = performance.now() + GAP;
    written = wanted;
    if (BY_ATTR) row.setAttribute("data-px", wanted);
    else row.style.setProperty("--px", `${wanted}px`);
  };
  const leave = () => {
    if (timer) clearTimeout(timer);
    timer = 0;
    if (BY_ATTR) row?.removeAttribute("data-px");
    else row?.style.removeProperty("--px");
    row = null;
  };
  const move = (event) => {
    if (event.pointerType !== "mouse" || !fine.matches || still.matches) return;
    const hit = event.target instanceof Element ? event.target.closest(ROWS) : null;
    if (hit !== row) {
      if (hit) left = hit.getBoundingClientRect().left;
      leave();
      row = hit;
      written = NaN;
      due = 0;
    }
    if (!row) return;
    wanted = Math.round((event.clientX - left) / 2) * 2;
    if (wanted === written) return;
    const wait = due - performance.now();
    if (wait <= 0) write();
    else if (!timer) timer = setTimeout(write, wait);
  };

  window.addEventListener("pointermove", move, { passive: true });
  return () => {
    window.removeEventListener("pointermove", move);
    leave();
  };
}
