<script>
  let { size = 32, fill = false, class: cls = "" } = $props();
  const small = $derived(!fill && size <= 56);
</script>

<span
  class="liked-mark {cls}"
  class:sm={small}
  style:width={fill ? "100%" : `${size}px`}
  style:height={fill ? "100%" : `${size}px`}
  role="img"
  aria-label="Liked Songs"
>
  <svg class="glyph" viewBox="0 0 24 24" aria-hidden="true" focusable="false">
    <use href="#i-heart-f" />
  </svg>
</span>

<style>
  .liked-mark {
    position: relative; display: grid; place-items: center; flex: none;
    border-radius: var(--r3);
    color: var(--fg);
    /* Opaque rose-to-plum ramp so dark stops keep chroma instead of muddying to brown. */
    background: linear-gradient(150deg,
      color-mix(in srgb, var(--rose) 90%, #ffffff) 0%,
      var(--rose) 18%,
      var(--rose-ink) 42%,
      #5a2b31 74%,
      #1b1013 100%);
    box-shadow: var(--ring), 0 18px 40px -16px color-mix(in srgb, var(--rose) 34%, transparent);
  }
  .glyph {
    display: block; width: 25%; height: 25%;
    filter: drop-shadow(0 2px 10px rgba(0, 0, 0, 0.32));
  }
  .liked-mark.sm { border-radius: var(--r1); box-shadow: var(--ring); }
  .liked-mark.sm .glyph { width: 46%; height: 46%; filter: none; }
</style>
