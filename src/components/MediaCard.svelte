<script>
  import { cardTone } from "../lib/covertone.svelte.js";
  import Cover from "./Cover.svelte";
  import Icon from "./Icon.svelte";

  /**
   * Shared media card for playlists, albums, shows, episodes, and artists.
   * Artist cards (circle + no play button) render as a single <button class="card">.
   */
  let {
    id = "",
    name = "",
    sub = "",
    src = "",
    srcs = [],
    circle = false,
    tone = true,
    class: extraClass = "",
    playClass = "",
    onOpen,
    onPlay = null,
    playDisabled = false,
    playBusy = false,
    playIcon = null,
    playLabel = "",
    art = null,
  } = $props();

  const toneArg = $derived(tone ? [src || srcs, id] : null);
  function maybeTone(node, arg) {
    let handle = arg ? cardTone(node, arg) : null;
    return {
      update(next) {
        if (next && handle) handle.update(next);
        else if (next) handle = cardTone(node, next);
        else { handle?.destroy(); handle = null; }
      },
      destroy() { handle?.destroy(); },
    };
  }
</script>

{#if circle && !onPlay && !art}
  <button class="card {extraClass}" use:maybeTone={toneArg} onclick={onOpen}>
    <span class="card-art">
      <Cover {src} {srcs} {id} {name} fill circle />
    </span>
    <span class="card-copy">
      <span class="card-name">{name}</span>
      <span class="card-sub">{sub}</span>
    </span>
  </button>
{:else}
  <div class="card {extraClass}" use:maybeTone={toneArg}>
    <div class="card-art">
      {#if art}
        {@render art()}
      {:else}
        <Cover {src} {srcs} {id} {name} fill lg={!circle} {circle} />
      {/if}
      <button class="card-open" aria-label={`Open ${name}`} onclick={onOpen}></button>
      {#if onPlay}
        <button
          class="card-play {playClass}"
          aria-label={playLabel || `Play ${name}`}
          title={playLabel || `Play ${name}`}
          disabled={playDisabled}
          onclick={onPlay}
        >
          <Icon name={playIcon ?? (playBusy ? "more" : "play")} size={15} />
        </button>
      {/if}
    </div>
    <button class="card-copy" onclick={onOpen}>
      <span class="card-name">{name}</span>
      <span class="card-sub">{sub}</span>
    </button>
  </div>
{/if}
