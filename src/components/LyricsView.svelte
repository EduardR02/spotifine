<script>
  import { tick, untrack } from "svelte";
  import {
    api,
    appSettings,
    currentPositionMs,
    loadTrackLyrics,
    navigate,
    playback,
    playbackIdentity,
    playheadEpoch,
    playheadHeartbeat,
    playheadVisible,
    trackLyrics,
  } from "../lib/state.svelte.js";
  import {
    activeLyricIndex,
    isInterludeText,
    lyricToPlaybackMs,
    nextLyricDelayMs,
    playbackToLyricMs,
  } from "../lib/lyrics.js";
  import { frame } from "../lib/window-frame.svelte.js";
  import { scrollbar } from "../lib/scrollbar.js";
  import Cover from "./Cover.svelte";
  import ArtistLinks from "./ArtistLinks.svelte";
  import Icon from "./Icon.svelte";

  let { track, active = true, onShowArtwork = () => {} } = $props();

  const SKELETON_WIDTHS = ["68%", "84%", "54%", "78%", "62%", "88%", "48%"];

  const trackId = $derived(track?.id ?? "");
  const isTrack = $derived(Boolean(track?.uri?.startsWith("spotify:track:")));
  const localOutput = $derived(!playback.output_device_id);
  const soloistActive = $derived(localOutput && appSettings.playback_backend === "soloist");
  const dspOutput = $derived(localOutput && !soloistActive);
  const effectiveEdit = $derived(dspOutput ? (track?.effective_edit ?? null) : null);

  const lyrics = $derived(trackLyrics.id === trackId ? trackLyrics.data : null);
  const loading = $derived(trackLyrics.id !== trackId ? isTrack : trackLyrics.loading);
  const error = $derived(trackLyrics.id === trackId ? trackLyrics.error : null);
  const lines = $derived(lyrics?.lines ?? []);
  const isSynced = $derived(lyrics?.sync_type === "LINE_SYNCED" && lines.length > 0);
  const isRtl = $derived(Boolean(lyrics?.is_rtl));

  let activeIndex = $state(-1);
  let userScrolled = $state(false);
  let bodyEl = $state(null);
  let scrollEl = $state(null);
  let lastScrolledTrack = "";
  let lineEls = [];

  function bindLine(node, index) {
    lineEls[index] = node;
    return {
      update(nextIndex) {
        if (nextIndex !== index) {
          if (lineEls[index] === node) lineEls[index] = undefined;
          index = nextIndex;
          lineEls[index] = node;
        }
      },
      destroy() {
        if (lineEls[index] === node) lineEls[index] = undefined;
      },
    };
  }

  $effect(() => {
    const current = track;
    if (active && playback.auth_state === "ready" && current?.id && current.uri?.startsWith("spotify:track:")) {
      untrack(() => loadTrackLyrics(current));
    }
  });

  // Reset manual scroll pause whenever the song changes or lyrics reload.
  $effect(() => {
    trackId;
    lyrics;
    userScrolled = false;
  });

  // Zero-overhead next-line timer: wakes only when the next line starts (never 60fps rAF).
  $effect(() => {
    const visible = active && playheadVisible();
    const playing = playback.playing && !playback.buffering;
    const synced = isSynced;
    const list = lines;
    const speed = playback.audible_playback_speed;
    const edit = effectiveEdit;
    const originalDurationMs = track?.duration_ms ?? 0;
    const wireDurationMs = playback.duration_ms ?? 0;
    playbackIdentity();
    playheadEpoch();
    playheadHeartbeat();

    if (!synced || !list.length) {
      activeIndex = -1;
      return;
    }

    let timer = 0;
    const syncAndSchedule = () => {
      const rawPosMs = currentPositionMs();
      const sourceMs = playbackToLyricMs(
        rawPosMs,
        edit,
        originalDurationMs,
        wireDurationMs,
      );
      const idx = activeLyricIndex(list, sourceMs);
      if (idx !== activeIndex) activeIndex = idx;
      if (!visible || !playing) return;
      if (wireDurationMs > 0 && rawPosMs >= wireDurationMs) return;
      const delay = nextLyricDelayMs(list, idx, sourceMs, speed, {
        edit,
        originalDurationMs,
        wireDurationMs,
      });
      if (delay !== null) {
        timer = setTimeout(syncAndSchedule, delay);
      }
    };

    untrack(syncAndSchedule);
    return () => clearTimeout(timer);
  });

  function scrollToLine(index, instant = false) {
    const root = scrollEl;
    if (!root) return;
    const behavior = instant || frame.reducedMotion ? "instant" : "smooth";
    if (index < 0) {
      root.scrollTo({ top: 0, behavior });
      return;
    }
    const target = lineEls[index];
    if (!target) return;
    const maxTop = Math.max(0, root.scrollHeight - root.clientHeight);
    const opticalOffset = root.clientHeight * 0.38;
    const nextTop = Math.max(0, Math.min(maxTop, target.offsetTop - opticalOffset + target.offsetHeight / 2));
    root.scrollTo({ top: nextTop, behavior });
  }

  // Keep active line centered smoothly unless the user scrolled away manually.
  $effect(() => {
    const idx = activeIndex;
    const synced = isSynced;
    const paused = userScrolled;
    const visible = active;
    const currentId = trackId;
    const el = scrollEl;
    if (!visible || !synced || !el || paused) return;

    const instant = lastScrolledTrack !== currentId;
    lastScrolledTrack = currentId;
    void tick().then(() => {
      if (!active || userScrolled || !isSynced) return;
      scrollToLine(idx, instant);
    });
  });

  // Detect user scroll intent (wheel, touch, scrollbar drag, keyboard nav) without fighting smooth scroll.
  $effect(() => {
    const host = bodyEl;
    const root = scrollEl;
    if (!host || !root || !isSynced) return;
    const canScroll = () => root.scrollHeight > root.clientHeight + 4;
    const pauseAutoScroll = () => {
      if (canScroll()) userScrolled = true;
    };
    const onPointerDown = (event) => {
      if (event.target?.closest?.(".sb, .sb-thumb") || event.target === root) pauseAutoScroll();
    };
    const onKeyDown = (event) => {
      if (["PageUp", "PageDown", "Home", "End", "ArrowUp", "ArrowDown"].includes(event.key)) {
        pauseAutoScroll();
      }
    };
    host.addEventListener("wheel", pauseAutoScroll, { passive: true });
    host.addEventListener("touchstart", pauseAutoScroll, { passive: true });
    host.addEventListener("pointerdown", onPointerDown, { passive: true });
    root.addEventListener("keydown", onKeyDown);
    return () => {
      host.removeEventListener("wheel", pauseAutoScroll);
      host.removeEventListener("touchstart", pauseAutoScroll);
      host.removeEventListener("pointerdown", onPointerDown);
      root.removeEventListener("keydown", onKeyDown);
    };
  });

  function seekToLine(line, index) {
    if (!isSynced || !track) return;
    const targetMs = lyricToPlaybackMs(
      line.start_time_ms,
      effectiveEdit,
      track.duration_ms ?? 0,
      playback.duration_ms ?? 0,
    );
    userScrolled = false;
    activeIndex = index;
    scrollToLine(index, false);
    api.seek(targetMs).catch(() => {});
  }

  function resync() {
    userScrolled = false;
    scrollToLine(activeIndex, false);
  }
</script>

<div class="lyrics-shell">
  {#if track}
    <div class="lyrics-identity">
      <button
        class="lyrics-cover-btn"
        type="button"
        disabled={!track.album_id}
        title={track.album_id ? "Go to album" : undefined}
        onclick={() => track.album_id && navigate("album", track.album_id)}
      >
        <Cover src={track.cover_url} id={track.album_id || track.uri} name={track.album_name || track.name} size={36} class="lyrics-cover" />
      </button>
      <div class="lyrics-meta">
        {#if track.album_id}
          <button class="lyrics-title" type="button" title="Go to album" onclick={() => navigate("album", track.album_id)}>
            {track.name}
          </button>
        {:else}
          <span class="lyrics-title">{track.name}</span>
        {/if}
        <ArtistLinks class="lyrics-artists" {track} />
      </div>
    </div>
  {/if}

  {#if !loading && !error && lyrics && !isSynced}
    <div class="lyrics-banner-wrap">
      <span class="lyrics-unsynced-pill">Lyrics aren't time-synced for this track</span>
    </div>
  {/if}

  <div class="lyrics-body" bind:this={bodyEl}>
    {#if loading}
      <div class="lyrics-skeleton" aria-label="Loading lyrics" role="status">
        {#each SKELETON_WIDTHS as width, i (i)}
          <span class="lyrics-sk-line" style:width style:animation-delay="{i * 90}ms"></span>
        {/each}
      </div>
    {:else if error}
      <div class="lyrics-empty" role="status">
        <span class="lyrics-empty-icon" aria-hidden="true"><Icon name="lyrics" size={26} /></span>
        <p class="lyrics-empty-title">Couldn't load lyrics</p>
        <p class="lyrics-empty-sub">Check your connection and try again.</p>
        <button class="pill glass lyrics-pill" type="button" onclick={() => loadTrackLyrics(track, { force: true })}>
          <Icon name="refresh" size={13} />Retry
        </button>
      </div>
    {:else if !lyrics || !lines.length}
      <div class="lyrics-empty" role="status">
        <span class="lyrics-empty-icon" aria-hidden="true"><Icon name="lyrics" size={26} /></span>
        <p class="lyrics-empty-title">No lyrics available for this song</p>
        <p class="lyrics-empty-sub">This track doesn't have lyrics on Spotify yet.</p>
        <button class="pill glass lyrics-pill" type="button" onclick={onShowArtwork}>
          Show artwork
        </button>
      </div>
    {:else}
      <div
        class="lyrics-scroll"
        bind:this={scrollEl}
        use:scrollbar={{ top: 12, bottom: 16 }}
        role="region"
        aria-label="Lyrics"
      >
        <div
          class="lyrics-list"
          class:unsynced-list={!isSynced}
          class:rtl={isRtl}
          dir={isRtl ? "rtl" : undefined}
        >
          {#each lines as line, i (`${trackId}-${i}`)}
            {@const interlude = isInterludeText(line.words)}
            {@const isCurrent = isSynced && i === activeIndex}
            {@const isPast = isSynced && activeIndex >= 0 && i < activeIndex}
            {#if isSynced}
              <button
                type="button"
                class="lyric-line synced"
                class:active={isCurrent}
                class:past={isPast}
                class:upcoming={!isCurrent && !isPast}
                class:interlude
                aria-current={isCurrent ? "true" : undefined}
                use:bindLine={i}
                onclick={() => seekToLine(line, i)}
              >
                {#if interlude}
                  <span
                    class="interlude-dots"
                    class:breathing={isCurrent && active && playback.playing && !frame.reducedMotion}
                    aria-label="Instrumental interlude"
                  >
                    <span></span><span></span><span></span>
                  </span>
                {:else}
                  {line.words}
                {/if}
              </button>
            {:else}
              <p class="lyric-line unsynced" class:interlude>
                {#if interlude}
                  <span class="interlude-dots" aria-label="Instrumental interlude">
                    <span></span><span></span><span></span>
                  </span>
                {:else}
                  {line.words}
                {/if}
              </p>
            {/if}
          {/each}

          {#if lyrics.provider}
            <p class="lyrics-provider">Lyrics provided by {lyrics.provider}</p>
          {/if}
        </div>
      </div>

      {#if userScrolled && isSynced && activeIndex >= 0}
        <button
          type="button"
          class="lyrics-sync-pill glass-plate"
          onclick={resync}
          title="Jump back to the current line"
        >
          <span class="sync-dot" aria-hidden="true"></span>Sync
        </button>
      {/if}
    {/if}
  </div>
</div>

<style>
  .lyrics-shell {
    position: absolute;
    inset: 0;
    z-index: 1;
    display: flex;
    flex-direction: column;
    border-radius: var(--np-corners);
    overflow: hidden;
    container-type: inline-size;
    background: linear-gradient(
      180deg,
      rgb(10 11 14 / 0.16) 0%,
      rgb(10 11 14 / 0.28) 45%,
      rgb(10 11 14 / 0.42) 100%
    );
  }

  .lyrics-identity {
    flex: none;
    display: flex;
    align-items: center;
    gap: var(--s3);
    padding: calc(var(--head-h) - 2px) var(--s6) var(--s3) var(--np-inset);
    border-bottom: 1px solid rgba(255, 255, 255, 0.06);
    background: linear-gradient(180deg, rgb(10 11 14 / 0.22) 0%, transparent 100%);
  }

  .lyrics-cover-btn {
    flex: none;
    display: block;
    border-radius: var(--r2);
    overflow: hidden;
    box-shadow: 0 6px 18px -6px rgba(0, 0, 0, 0.65);
    transition: transform var(--d1) var(--ease);
  }
  .lyrics-cover-btn:not(:disabled):hover {
    transform: scale(1.04);
  }
  .lyrics-cover-btn:disabled {
    cursor: default;
  }

  .lyrics-meta {
    display: flex;
    flex-direction: column;
    min-width: 0;
    gap: 1px;
  }

  .lyrics-title {
    display: block;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
    text-align: left;
    color: var(--fg);
    font-size: var(--t-13);
    font-weight: var(--w-semi);
    line-height: 1.3;
    letter-spacing: -0.01em;
    transition: opacity var(--d1) var(--ease);
  }
  button.lyrics-title:hover {
    opacity: 0.85;
  }

  .lyrics-meta :global(.lyrics-artists) {
    min-width: 0;
    color: var(--fg-2);
    font-size: var(--t-11);
    line-height: 1.3;
  }

  .lyrics-banner-wrap {
    flex: none;
    padding: var(--s3) var(--s6) 0 var(--np-inset);
  }

  .lyrics-unsynced-pill {
    display: inline-flex;
    align-items: center;
    height: 24px;
    padding: 0 11px;
    border-radius: var(--rf);
    background: linear-gradient(180deg, rgba(255, 255, 255, 0.10), rgba(255, 255, 255, 0.04));
    box-shadow:
      inset 0 0 0 1px rgba(255, 255, 255, 0.14),
      inset 0 1px 0 rgba(255, 255, 255, 0.18);
    color: var(--fg-1);
    font-family: var(--font-small);
    font-size: var(--t-11);
    letter-spacing: 0.01em;
  }

  .lyrics-body {
    position: relative;
    flex: 1 1 auto;
    min-height: 0;
    display: flex;
    flex-direction: column;
  }

  .lyrics-scroll {
    flex: 1 1 auto;
    min-height: 0;
    overflow-y: auto;
    overflow-x: hidden;
    overscroll-behavior: contain;
    -webkit-mask-image: linear-gradient(
      180deg,
      transparent 0,
      #000 48px,
      #000 calc(100% - 72px),
      transparent 100%
    );
    mask-image: linear-gradient(
      180deg,
      transparent 0,
      #000 48px,
      #000 calc(100% - 72px),
      transparent 100%
    );
  }

  .lyrics-list {
    display: flex;
    flex-direction: column;
    align-items: stretch;
    gap: 2px;
    padding: 28% var(--s6) 44% var(--np-inset);
  }
  .lyrics-list.unsynced-list {
    padding-top: var(--s7);
    padding-bottom: var(--s9);
  }
  .lyrics-list.rtl {
    text-align: right;
  }

  .lyric-line {
    display: block;
    width: 100%;
    padding: 8px 0;
    border: 0;
    border-radius: var(--r2);
    background: none;
    text-align: inherit;
    font-family: var(--font-display, var(--font));
    font-size: clamp(17px, 5.2cqi, 22px);
    font-weight: 500;
    line-height: 1.38;
    letter-spacing: -0.02em;
    overflow-wrap: anywhere;
    transform-origin: left center;
    transition:
      color 220ms cubic-bezier(0.22, 1, 0.36, 1),
      opacity 220ms cubic-bezier(0.22, 1, 0.36, 1),
      transform 220ms cubic-bezier(0.22, 1, 0.36, 1),
      text-shadow 220ms cubic-bezier(0.22, 1, 0.36, 1);
  }
  .lyrics-list.rtl .lyric-line {
    transform-origin: right center;
  }

  .lyric-line.synced {
    cursor: pointer;
  }
  .lyric-line.past {
    color: rgba(255, 255, 255, 0.36);
  }
  .lyric-line.upcoming {
    color: rgba(255, 255, 255, 0.62);
  }
  .lyric-line.synced:hover:not(.active) {
    color: rgba(255, 255, 255, 0.92);
  }
  .lyric-line.active {
    color: var(--fg);
    font-weight: 600;
    transform: scale(1.015);
    text-shadow:
      0 0 24px color-mix(in srgb, var(--tone-glow) 52%, rgba(255, 255, 255, 0.22)),
      0 1px 14px rgba(255, 255, 255, 0.16);
  }
  .lyric-line.unsynced {
    color: rgba(255, 255, 255, 0.86);
    cursor: default;
  }

  :global(:root[data-kbd-nav]) .lyric-line.synced:focus-visible {
    outline: 2px solid color-mix(in srgb, var(--accent) 85%, #ffffff);
    outline-offset: 4px;
  }

  .lyric-line.interlude {
    padding-block: 12px;
  }

  .interlude-dots {
    display: inline-flex;
    align-items: center;
    gap: 7px;
    height: 1em;
    vertical-align: middle;
  }
  .interlude-dots > span {
    width: 6px;
    height: 6px;
    border-radius: 50%;
    background: currentColor;
    opacity: 0.72;
  }
  .interlude-dots.breathing > span {
    animation: interlude-breathe 1.6s cubic-bezier(0.4, 0, 0.2, 1) infinite;
  }
  .interlude-dots.breathing > span:nth-child(2) {
    animation-delay: 0.22s;
  }
  .interlude-dots.breathing > span:nth-child(3) {
    animation-delay: 0.44s;
  }

  @keyframes interlude-breathe {
    0%, 100% {
      opacity: 0.35;
      transform: scale(0.86);
    }
    50% {
      opacity: 1;
      transform: scale(1.18);
    }
  }

  .lyrics-provider {
    margin-top: var(--s7);
    color: var(--fg-3);
    font-family: var(--font-small);
    font-size: var(--t-11);
    letter-spacing: 0.01em;
    opacity: 0.85;
  }

  .lyrics-sync-pill {
    position: absolute;
    left: 50%;
    bottom: var(--s5);
    z-index: 4;
    transform: translateX(-50%);
    display: inline-flex;
    align-items: center;
    gap: 7px;
    height: 32px;
    padding: 0 14px 0 12px;
    border-radius: var(--rf);
    background:
      linear-gradient(180deg, rgba(255, 255, 255, 0.16), rgba(255, 255, 255, 0.06)),
      var(--tint-plate);
    color: var(--fg);
    font-family: var(--font-small);
    font-size: var(--t-11);
    font-weight: var(--w-semi);
    letter-spacing: 0.03em;
    cursor: pointer;
    box-shadow:
      inset 0 0 0 1px rgba(255, 255, 255, 0.22),
      inset 0 1px 0 rgba(255, 255, 255, 0.30),
      0 10px 28px -6px rgba(0, 0, 0, 0.68);
    animation: sync-pill-in 180ms cubic-bezier(0.22, 1, 0.36, 1) both;
    transition:
      transform var(--d1) var(--ease),
      background var(--d1) var(--ease),
      box-shadow var(--d1) var(--ease),
      color var(--d1) var(--ease);
  }
  .lyrics-sync-pill:hover {
    color: #ffffff;
    background:
      linear-gradient(180deg, rgba(255, 255, 255, 0.23), rgba(255, 255, 255, 0.10)),
      var(--tint-plate);
    box-shadow:
      inset 0 0 0 1px rgba(255, 255, 255, 0.32),
      inset 0 1px 0 rgba(255, 255, 255, 0.40),
      0 12px 30px -6px rgba(0, 0, 0, 0.72);
    transform: translateX(-50%) translateY(-1px);
  }
  .lyrics-sync-pill:active {
    background:
      linear-gradient(180deg, rgba(255, 255, 255, 0.12), rgba(255, 255, 255, 0.05)),
      var(--tint-plate);
    transform: translateX(-50%) translateY(0);
  }
  .sync-dot {
    width: 6px;
    height: 6px;
    border-radius: 50%;
    background: var(--fg);
    box-shadow: 0 0 8px rgba(255, 255, 255, 0.55);
  }

  @keyframes sync-pill-in {
    from {
      opacity: 0;
      transform: translateX(-50%) translateY(8px);
    }
    to {
      opacity: 1;
      transform: translateX(-50%) translateY(0);
    }
  }

  .lyrics-skeleton {
    display: flex;
    flex-direction: column;
    gap: 20px;
    padding: var(--s8) var(--s6) var(--s6) var(--np-inset);
  }
  .lyrics-sk-line {
    display: block;
    height: 18px;
    border-radius: var(--r2);
    background: rgba(255, 255, 255, 0.09);
    animation: lyrics-pulse 1.5s ease-in-out infinite;
  }

  @keyframes lyrics-pulse {
    0%, 100% {
      opacity: 0.32;
    }
    50% {
      opacity: 0.72;
    }
  }

  .lyrics-empty {
    flex: 1 1 auto;
    display: flex;
    flex-direction: column;
    align-items: center;
    justify-content: center;
    gap: var(--s2);
    padding: var(--s7) var(--s6);
    text-align: center;
  }
  .lyrics-empty-icon {
    display: grid;
    place-items: center;
    width: 52px;
    height: 52px;
    margin-bottom: var(--s2);
    border-radius: var(--rf);
    background: linear-gradient(180deg, rgba(255, 255, 255, 0.10), rgba(255, 255, 255, 0.04));
    box-shadow:
      inset 0 0 0 1px rgba(255, 255, 255, 0.14),
      inset 0 1px 0 rgba(255, 255, 255, 0.18);
    color: var(--fg-2);
  }
  .lyrics-empty-title {
    color: var(--fg-1);
    font-size: var(--t-15);
    font-weight: var(--w-semi);
    letter-spacing: -0.01em;
  }
  .lyrics-empty-sub {
    max-width: 240px;
    color: var(--fg-3);
    font-size: var(--t-12);
    line-height: 1.45;
  }
  .lyrics-pill {
    margin-top: var(--s3);
  }

  @media (prefers-reduced-motion: reduce) {
    .lyric-line,
    .lyrics-cover-btn,
    .lyrics-title,
    .lyrics-pill,
    .lyrics-sync-pill,
    .lyrics-sk-line,
    .interlude-dots.breathing > span {
      animation: none;
      transition: none;
    }
    .lyric-line.active,
    .lyrics-cover-btn:not(:disabled):hover,
    .lyrics-pill:hover {
      transform: none;
    }
    .lyrics-sync-pill:hover,
    .lyrics-sync-pill:active {
      transform: translateX(-50%);
    }
  }
</style>
