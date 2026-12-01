<script>
  import {
    route,
    detail,
    search,
    queueSearch,
    submitSearch,
    ui,
    playback,
    togglePlay,
    navigate,
    goBack,
    goForward,
    canGoBack,
    canGoForward,
    getTrackEditorTrack,
    pageTitle,
  } from "../lib/state.svelte.js";
  import Icon from "./Icon.svelte";
  import SearchField from "./SearchField.svelte";
  import WindowControls from "./WindowControls.svelte";
  import { drawsWindowControls } from "../lib/window-frame.svelte.js";
  import { nowPlayingShown } from "../lib/panel.svelte.js";
  import { watchStuckHeight } from "../lib/sticky.js";

  let field = $state(null);
  const framed = $derived(drawsWindowControls && !nowPlayingShown());

  $effect(() => {
    ui.searchFocusTick;
    if (route.name === "search") field?.focus();
  });

  // Single IntersectionObserver watches both topbar edge (glass activation) and header sentinel (title reveal).
  let sentinel = $state(null);
  let edge = $state(null);
  let scrolled = $state(false);
  let covering = $state(false);
  let stuckHeight = $state(0);

  $effect(() => watchStuckHeight((height) => (stuckHeight = height)));

  $effect(() => {
    if (!edge || !sentinel) return;
    const root = edge.closest(".scroll");
    if (!root) return;
    const observer = new IntersectionObserver((entries) => {
      for (const entry of entries) {
        if (entry.target === edge) covering = !entry.isIntersecting;
        else if (entry.target === sentinel) scrolled = !entry.isIntersecting;
      }
    }, { root });
    observer.observe(edge);
    observer.observe(sentinel);
    return () => observer.disconnect();
  });

  const ARTIST_SUBROUTES = {
    discography: "Discography",
    "fans-also-like": "Fans also like",
    "appears-on": "Appears On",
    "artist-playlists": "Artist playlists",
    "discovered-on": "Discovered on",
  };
  const PAGE_TITLE_ROUTES = new Set(["show", "episode", "profile"]);

  const title = $derived.by(() => {
    const name = route.name;
    if (name === "made-for-you") return "Made for you";
    if (name === "playlist") return detail.playlist?.name ?? "";
    if (name === "album") return detail.album?.name ?? "";
    if (name === "artist") return detail.artist?.name ?? "";
    if (name === "radio") {
      return detail.radio?.seed_kind === "artist"
        ? `${detail.radio.seed_artist?.name ?? "Artist"} Radio`
        : detail.radio?.seed?.name ? `${detail.radio.seed.name} Radio` : "";
    }
    if (ARTIST_SUBROUTES[name]) return detail.artist ? `${detail.artist.name} / ${ARTIST_SUBROUTES[name]}` : "";
    if (name === "track-editor") return getTrackEditorTrack(route.id, route.param)?.name ?? "Track edit";
    if (PAGE_TITLE_ROUTES.has(name) && pageTitle.route === `${name}\u0000${route.id ?? ""}`) return pageTitle.text;
    return "";
  });

  function onInput(e) {
    const input = e.currentTarget;
    search.query = input.value;
    if (route.name !== "search" && search.query.trim()) navigate("search");
    queueSearch(search.query);
    // Sync back if queueSearch consumed a pasted Spotify link and cleared search.query.
    if (input.value !== search.query) input.value = search.query;
  }

  function clearSearch() {
    search.query = "";
    queueSearch("");
    field?.focus();
  }

  function onSubmit(e) {
    e.preventDefault();
    if (!search.query.trim()) return;
    if (route.name !== "search") navigate("search");
    submitSearch(search.query);
  }
</script>

<div class="topbar-sentinel" aria-hidden="true" bind:this={sentinel}></div>
<div class="topbar-sentinel topbar-edge" aria-hidden="true" bind:this={edge}></div>

{#if covering || stuckHeight > 0}
  <div class="scroll-top-band" style:--stuck-h="{stuckHeight}px" aria-hidden="true"></div>
{/if}

<div class="topbar" class:scrolled class:covering={covering || stuckHeight > 0} class:framed data-tauri-drag-region="deep">
  <div class="hist">
    <button class="round" title="Back (Alt ←)" disabled={!canGoBack()} onclick={goBack}>
      <Icon name="back" size={16} />
    </button>
    <button class="round" title="Forward (Alt →)" disabled={!canGoForward()} onclick={goForward}>
      <Icon name="forward" size={16} />
    </button>
  </div>

  <div class="topbar-title" class:has={!!title}>
    {#if title && ui.paneWidth >= 620}
      <button class="topbar-play" title={playback.playing ? "Pause" : "Play"} onclick={togglePlay}>
        <Icon name={playback.playing ? "pause" : "play"} size={12} />
      </button>
      <span class="t">{title}</span>
    {/if}
  </div>

  <SearchField
    bind:input={field}
    value={search.query}
    onsubmit={onSubmit}
    oninput={onInput}
    onClear={clearSearch}
    onfocus={() => route.name !== "search" && navigate("search")}
    placeholder="Search or paste a Spotify link"
    ariaLabel="Search songs, albums, artists, playlists or paste a Spotify link"
    aria-invalid={!!search.link?.error}
    clearTitle="Clear search"
    clearLabel="Clear search"
  />

  {#if framed}<WindowControls />{/if}
</div>
