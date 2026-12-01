<script module>
  import { api } from "../lib/state.svelte.js";

  /** Enable shuffle and start a queue from index 0 with automaticStart. */
  export async function shuffleQueue(tracks, source) {
    if (!tracks?.length) return;
    await api.setShuffle(true);
    await api.playQueue([...tracks], 0, source, { automaticStart: true });
  }
</script>

<script>
  import { navigate } from "../lib/state.svelte.js";

  /**
   * Shared wash-tinted page frame with optional standard unavailable/loading states.
   * Callers with custom states can simply pass `ready={true}` and render inside `children`.
   */
  let {
    tone,
    soft = false,
    class: extraClass = "",
    busy = false,
    ready = true,
    error = "",
    tag = "",
    artSize = 0,
    circleArt = false,
    errorHeading = "This page could not be loaded.",
    onRetry = null,
    showLibraryBack = false,
    loadingActions = false,
    loadingLabel = "",
    element = $bindable(null),
    loadingBody = null,
    children,
  } = $props();
</script>

<section
  class="view page wash {extraClass}"
  class:soft
  bind:this={element}
  aria-busy={busy || undefined}
  style:--tone-wash={tone.wash}
  style:--tone-wash-deep={tone.washDeep}
  style:--tone-glow={tone.glow}
>
  {#if ready}
    {@render children?.()}
  {:else if error}
    {#if tag}
      <header class="detail-head">
        <span
          class="{circleArt ? '' : 'art lg '}skeleton"
          style:width="{artSize}px"
          style:height="{artSize}px"
          style:border-radius={circleArt ? "var(--rf)" : null}
        ></span>
        <div>
          <span class="tag">{tag}</span>
          <h1 class="detail-title">Unavailable</h1>
        </div>
      </header>
    {/if}
    <div class="empty failed">
      <p class="h">{errorHeading}</p>
      <p class="why">{error}</p>
      {#if onRetry || showLibraryBack}
        <div class="actions">
          {#if onRetry}<button class="pill" onclick={onRetry}>Try again</button>{/if}
          {#if showLibraryBack}
            <button class="link-more" onclick={() => navigate("library")}>Back to your library</button>
          {/if}
        </div>
      {/if}
    </div>
  {:else}
    {#if artSize}
      <header class="detail-head" role={loadingLabel ? "status" : undefined} aria-label={loadingLabel || undefined}>
        <span
          class="{circleArt ? '' : 'art lg '}skeleton"
          style:width="{artSize}px"
          style:height="{artSize}px"
          style:border-radius={circleArt ? "var(--rf)" : null}
        ></span>
        <div>
          <span class="skeleton line sm" style="width:72px;height:19px;border-radius:var(--rf)"></span>
          <span class="skeleton line lg" style="height:46px;width:min(420px,70%)"></span>
          <span class="skeleton line sm" style="width:180px"></span>
          {#if loadingActions}
            <div class="actions">
              <span class="skeleton" style="width:48px;height:48px;border-radius:var(--rf)"></span>
              <span class="skeleton" style="width:40px;height:40px;border-radius:var(--rf)"></span>
            </div>
          {/if}
        </div>
      </header>
    {/if}
    {@render loadingBody?.()}
  {/if}
</section>
