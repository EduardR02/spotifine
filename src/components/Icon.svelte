<script>
  let { name, size = 24 } = $props();

  const ALIASES = {
    previous: "prev",
    forward: "fwd",
    volume: "vol",
  };

  const id = $derived(`#i-${ALIASES[name] ?? name}`);
</script>

<!-- Explicit width/height attributes + inline CSS + flex:none prevent layout shifts if a symbol is missing. -->
<svg
  class="icon"
  width={size}
  height={size}
  style:width="{size}px"
  style:height="{size}px"
  aria-hidden="true"
  focusable="false"
>
  <use href={id} />
</svg>

<style>
  .icon {
    display: block;
    flex: none;
  }
</style>
