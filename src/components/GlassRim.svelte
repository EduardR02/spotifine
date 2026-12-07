<script module>
  // Single shared ResizeObserver across all persistent glass planes — reads
  // entry.borderBoxSize directly with zero forced getBoundingClientRect reflows.
  const callbacks = new WeakMap();
  let sharedObserver = null;
  let pending = null;
  let raf = 0;
  let nextId = 0;

  function flush() {
    raf = 0;
    const batch = pending;
    pending = null;
    if (!batch) return;
    for (const [el, box] of batch) callbacks.get(el)?.(box);
  }

  function observePlane(el, cb) {
    callbacks.set(el, cb);
    if (!sharedObserver && typeof ResizeObserver !== "undefined") {
      sharedObserver = new ResizeObserver((entries) => {
        pending ??= new Map();
        for (const entry of entries) {
          const b = entry.borderBoxSize?.[0];
          const w = b ? b.inlineSize : entry.target.clientWidth;
          const h = b ? b.blockSize : entry.target.clientHeight;
          pending.set(entry.target, [w, h]);
        }
        if (!raf) raf = requestAnimationFrame(flush);
      });
    }
    sharedObserver?.observe(el, { box: "border-box" });
    return () => {
      callbacks.delete(el);
      sharedObserver?.unobserve(el);
      pending?.delete(el);
    };
  }
</script>

<script>
  // Single continuous geometric-precision SVG stroke around persistent glass
  // planes (.sidebar, .pane, .player). Avoids mask-composite corner aliasing,
  // horizontal/vertical strip seams at y = 12px, and full-plane mask passes.
  let svgEl = $state(null);
  let size = $state({ w: 0, h: 0 });
  const uid = `gr-${++nextId}`;

  $effect(() => {
    const parent = svgEl?.parentElement;
    if (!parent) return;
    return observePlane(parent, ([rw, rh]) => {
      const w = Math.round(rw * 2) / 2;
      const h = Math.round(rh * 2) / 2;
      if (w !== size.w || h !== size.h) size = { w, h };
    });
  });
</script>

<svg
  class="glass-rim-svg"
  bind:this={svgEl}
  width={size.w || undefined}
  height={size.h || undefined}
  viewBox={size.w && size.h ? `0 0 ${size.w} ${size.h}` : undefined}
  aria-hidden="true"
>
  {#if size.w > 2 && size.h > 2}
    <defs>
      <linearGradient id={uid} x1="0" y1="0" x2="0.35" y2="1">
        <stop offset="0%" stop-color="#ffffff" style="stop-opacity: var(--rim-top)" />
        <stop offset="28%" stop-color="#ffffff" style="stop-opacity: var(--rim-mid)" />
        <stop offset="76%" stop-color="#ffffff" style="stop-opacity: var(--rim-low)" />
        <stop offset="100%" stop-color="#ffffff" style="stop-opacity: var(--rim-bot)" />
      </linearGradient>
    </defs>
    <rect
      x="0.5"
      y="0.5"
      width={size.w - 1}
      height={size.h - 1}
      rx="11.5"
      ry="11.5"
      fill="none"
      stroke={`url(#${uid})`}
      stroke-width="1"
      shape-rendering="geometricPrecision"
    />
  {/if}
</svg>
