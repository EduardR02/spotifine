<script>
  /** Reusable track-row and media-card loading skeletons. */
  let {
    kind = "rows",
    count = 8,
    art = true,
    trailing = false,
    wrap = true,
    cols = "",
    circle = false,
    twoLines = true,
    seedOffset = 0,
    class: extraClass = "",
    style = "",
  } = $props();

  const effectiveCols = $derived(
    cols || `28px ${art ? "36px " : ""}minmax(0,1fr) 52px${trailing ? " 28px" : ""}`,
  );
</script>

{#snippet rowItems()}
  {#each Array.from({ length: count }) as _, i (i)}
    <div class="sk-row" style={wrap ? null : `--cols:${effectiveCols}`}>
      <span class="sk" style="width:12px"></span>
      {#if art}<span class="sk art"></span>{/if}
      <span class="sk-stack">
        <span class="sk a" style="width:{64 - (((i + seedOffset) * 7) % 24)}%"></span>
        <span class="sk b" style="width:{31 - (((i + seedOffset) * 5) % 11)}%"></span>
      </span>
      <span class="sk" style="width:28px;justify-self:end"></span>
      {#if trailing}<span></span>{/if}
    </div>
  {/each}
{/snippet}

{#if kind === "cards"}
  {#each Array.from({ length: count }) as _, i (i)}
    <div class="card" aria-hidden="true">
      <span
        class="skeleton"
        style="display:block;aspect-ratio:1;width:100%;border-radius:{circle ? 'var(--rf)' : 'var(--r3)'}"
      ></span>
      <span class="card-copy">
        <span class="skeleton line" style="width:{72 - (((i + seedOffset) * 11) % 28)}%;height:12px;margin:0"></span>
        {#if twoLines}
          <span class="skeleton line sm" style="width:40%;height:10px;margin:6px 0 0"></span>
        {/if}
      </span>
    </div>
  {/each}
{:else if wrap}
  <div class="tl {extraClass}" style={style || undefined} style:--cols={effectiveCols} aria-hidden="true">
    {@render rowItems()}
  </div>
{:else}
  {@render rowItems()}
{/if}
