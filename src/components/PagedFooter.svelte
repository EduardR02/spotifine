<script>
  import Icon from "./Icon.svelte";

  /** Shared sentinel footer for paged lists (Discography, Appears On). */
  let {
    loading = false,
    count = 0,
    total = 0,
    hasMore = false,
    error = "",
    unit = "releases",
    loadingLabel = "Loading releases…",
    onLoadMore,
    class: extraClass = "paged-foot",
    sentinel = $bindable(null),
  } = $props();
</script>

<div class={extraClass} bind:this={sentinel}>
  {#if loading && count}
    <span class="paged-status">{loadingLabel}</span>
  {:else if error && hasMore}
    <button class="pill" onclick={onLoadMore}>Try again</button>
  {:else if hasMore && count}
    <button class="pill" onclick={onLoadMore}>
      Load more<Icon name="chevron-down" size={14} />
    </button>
  {:else if count}
    <span class="paged-status">
      <span class="tnum">{count}</span>{total && total !== count ? ` of ${total}` : ""} {unit}
    </span>
  {/if}
</div>
{#if error}<p class="inline-error" role="alert">{error}</p>{/if}

<style>
  .paged-foot { display: flex; justify-content: center; align-items: center; min-height: 56px; padding-top: var(--s6); }
  .paged-status { color: var(--fg-2); font-size: var(--t-12); }
</style>
