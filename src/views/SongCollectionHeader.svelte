<script>
  import Cover from "../components/Cover.svelte";
  import Icon from "../components/Icon.svelte";
  import { playback } from "../lib/state.svelte.js";
  import { formatTotal } from "../lib/time.js";

  let {
    tag, title, titleContent, byline, year, tracks,
    artSize, coverId, coverName, coverSrc, coverSources,
    playingThis, onPlay, onShuffle, playDisabled = null, shuffleBusy = null,
    actionsElement = $bindable(null), children, belowActions,
  } = $props();
</script>

<header class="detail-head">
  <Cover src={coverSrc} srcs={coverSources} id={coverId} name={coverName ?? title} size={artSize} lg raised />
  <div>
    <span class="tag">{tag}</span>
    {#if titleContent}{@render titleContent()}{:else}<h1 class="detail-title">{title}</h1>{/if}
    <p class="detail-meta">
      {@render byline()}
      {#if year}<span class="sep">/</span><span class="num">{year}</span>{/if}
      <span class="sep">/</span><span class="num">{tracks.length} songs</span>
      {#if tracks.length}<span class="sep">/</span><span class="num">{formatTotal(tracks)}</span>{/if}
    </p>
    <div class="actions" bind:this={actionsElement}>
      <button class="play-lg" title={playingThis ? (playback.playing ? "Pause" : "Resume") : "Play"} onclick={onPlay} disabled={playDisabled ?? !tracks.length}>
        <Icon name={playingThis && playback.playing ? "pause" : "play"} size={22} />
      </button>
      <button class="btn-round lg" title="Shuffle" aria-label="Shuffle" aria-busy={shuffleBusy} onclick={onShuffle} disabled={!tracks.length || !!shuffleBusy}>
        <Icon name="shuffle" size={20} />
      </button>
      {@render children?.()}
    </div>
    {@render belowActions?.()}
  </div>
</header>
