<script>
  import { untrack } from "svelte";
  import {
    library,
    libraryState,
    route,
    playback,
    navigate,
    ui,
    ensurePersonalizedDiscovery,
    mergePersonalizedPlaylists,
    presentation,
    libraryKind,
  } from "../lib/state.svelte.js";
  import { playPlaylistById, playAlbumById, playLikedSongs, cardPlay } from "../lib/play.js";
  import { coverTone } from "../lib/covertone.svelte.js";
  import LikedMark from "../components/LikedMark.svelte";
  import DetailShell from "../components/DetailShell.svelte";
  import MediaCard from "../components/MediaCard.svelte";
  import SkeletonRows from "../components/SkeletonRows.svelte";
  import { playlistSubtitle } from "../lib/artist.js";
  import { rowWindow, watchScrollFrame, collectIndices } from "../lib/virtual.svelte.js";

  const greeting = $derived.by(() => {
    const h = new Date().getHours();
    if (h < 5) return "Good night";
    if (h < 12) return "Good morning";
    if (h < 18) return "Good afternoon";
    return "Good evening";
  });

  const uniqueLibrary = $derived.by(() => {
    const seen = new Set();
    return library.filter((playlist) => {
      const id = playlist?.id;
      if (!id || seen.has(id)) return false;
      seen.add(id);
      return true;
    });
  });

  // Render immediately from cached library on cold start; fresh rootlist updates rows in place.
  const homeReady = $derived(libraryState.fresh || (libraryState.loaded && uniqueLibrary.length > 0));
  // Avoid flashing skeletons during the 5-30ms IPC round-trip that hydrates cached playlists.
  let showHomeSkeleton = $state(false);
  $effect(() => {
    if (homeReady) { showHomeSkeleton = false; return; }
    const timer = setTimeout(() => { showHomeSkeleton = true; }, 120);
    return () => clearTimeout(timer);
  });

  const recentlyPlayed = $derived.by(() => {
    if (!homeReady) return [];
    return uniqueLibrary
      .filter((playlist) => Number.isFinite(Number(playlist?.last_played)))
      .slice()
      .sort((a, b) => Number(b.last_played) - Number(a.last_played));
  });

  const cardsPerRow = $derived.by(() => {
    const usable = (ui.paneWidth || 1200) - 48;
    return Math.max(2, Math.min(7, Math.floor((usable + 20) / 178)));
  });

  const recentShelf = $derived(recentlyPlayed.slice(0, cardsPerRow));
  const recentIds = $derived(new Set(recentShelf.map((p) => p.id)));

  $effect(() => {
    if (route.name !== "library" || playback.ready !== true || playback.auth_state !== "ready" || !libraryState.loaded) return;
    untrack(() => ensurePersonalizedDiscovery(library));
  });

  const madeForYouCandidates = $derived.by(() =>
    homeReady ? mergePersonalizedPlaylists(uniqueLibrary).filter((p) => !recentIds.has(p.id)) : [],
  );
  const madeForYouInitialCount = $derived(cardsPerRow * 2);
  const madeForYou = $derived(madeForYouCandidates.slice(0, madeForYouInitialCount));
  const canSeeAllMadeForYou = $derived(madeForYouCandidates.length > madeForYouInitialCount);
  const shownIds = $derived(new Set([...recentShelf, ...madeForYouCandidates].map((p) => p.id)));
  const remainingLibrary = $derived(uniqueLibrary.filter((p) => !shownIds.has(p.id)));

  let pageEl = $state(null);
  let libraryGrid = $state(null);
  const gridGeometry = $state({ columns: 1, width: 0, height: 0, gap: 0 });
  let firstCard = $state(0);
  let lastCard = $state(14);
  let focusedCard = $state("");

  const libraryCards = $derived(presentation.name ? remainingLibrary : [{ id: "liked" }, ...remainingLibrary]);
  const cardIndex = $derived(new Map(libraryCards.map((card, index) => [card.id, index])));
  const gridRows = $derived(Math.ceil(libraryCards.length / gridGeometry.columns));
  const gridPitch = $derived(gridGeometry.height + gridGeometry.gap);
  const renderedCards = $derived.by(() => {
    const focused = cardIndex.get(focusedCard);
    const extra = focused != null ? [focused - 1, focused, focused + 1] : [];
    return collectIndices(firstCard, lastCard, libraryCards.length, extra).map((index) => ({
      card: libraryCards[index],
      index,
    }));
  });

  function measureCardWindow() {
    const scroller = libraryGrid?.closest(".scroll");
    if (!scroller || !gridGeometry.height) return;
    const { first, last } = rowWindow(libraryGrid, scroller, gridPitch, 2, gridRows);
    firstCard = first * gridGeometry.columns;
    lastCard = Math.min(libraryCards.length, last * gridGeometry.columns);
  }

  function retainCardFocus(event) {
    const cell = event.target.closest("[data-library-card]");
    if (cell) focusedCard = cell.dataset.libraryCard;
  }

  function releaseCardFocus(event) {
    if (!libraryGrid?.contains(event.relatedTarget)) focusedCard = "";
  }

  $effect(() => {
    const grid = libraryGrid;
    const page = pageEl;
    if (!grid || !page) return;
    const scroller = grid.closest(".scroll");
    if (!scroller) return;
    let sample = null;
    const handle = watchScrollFrame(scroller, measureCardWindow, [grid, page], () => measureGeometry());
    function measureGeometry() {
      const style = getComputedStyle(grid);
      const widths = style.gridTemplateColumns.split(" ").map(Number.parseFloat).filter(Number.isFinite);
      const card = grid.querySelector(".library-cell > .card");
      if (!widths.length || !card) return;
      if (sample !== card) {
        if (sample) handle.ro.unobserve(sample);
        sample = card;
        handle.ro.observe(sample);
      }
      gridGeometry.columns = widths.length;
      gridGeometry.width = widths[0];
      gridGeometry.gap = Number.parseFloat(style.rowGap) || 0;
      gridGeometry.height = card.getBoundingClientRect().height;
      measureCardWindow();
    }
    untrack(measureGeometry);
    return () => handle.destroy();
  });

  $effect(() => {
    libraryCards; recentShelf; madeForYou;
    if (libraryGrid) untrack(measureCardWindow);
  });

  const tonePlaylist = $derived(homeReady ? (recentShelf[0] ?? uniqueLibrary[0] ?? null) : null);
  const tone = $derived(coverTone(tonePlaylist?.cover_url || tonePlaylist?.cover_urls, tonePlaylist?.id ?? "home"));

  const busy = $state({ id: "" });
  let error = $state("");

  async function play(pl) {
    const album = libraryKind(pl) === "album";
    error = "";
    error = await cardPlay(
      busy,
      pl.id,
      () => (album ? playAlbumById(pl.id) : playPlaylistById(pl.id)),
      album ? "Could not play this album." : "Could not play this playlist.",
    );
  }

  async function playLiked() {
    error = "";
    error = await cardPlay(busy, "liked", playLikedSongs, "Could not play Liked Songs.");
  }
</script>

{#snippet likedCard(canPlay)}
  <MediaCard
    class="liked-card"
    id="liked"
    name="Liked Songs"
    sub="Your collection"
    tone={false}
    playClass="saved"
    onOpen={() => navigate("liked")}
    onPlay={canPlay ? playLiked : null}
    playDisabled={!!busy.id}
    playBusy={busy.id === "liked"}
  >
    {#snippet art()}<LikedMark fill />{/snippet}
  </MediaCard>
{/snippet}

{#snippet playlistCard(pl)}
  <MediaCard
    id={pl.id}
    name={pl.name}
    sub={playlistSubtitle(pl)}
    src={pl.cover_url}
    srcs={pl.cover_urls ?? []}
    onOpen={() => navigate(libraryKind(pl), pl.id)}
    onPlay={() => play(pl)}
    playDisabled={!!busy.id}
    playBusy={busy.id === pl.id}
  />
{/snippet}

<DetailShell {tone} soft bind:element={pageEl}>
  <div style="padding:var(--s4) 0 var(--s6)">
    <h1 class="page-title">{greeting}</h1>
  </div>

  {#if !homeReady}
    {#if showHomeSkeleton}
      <div class="section home-shelf-section" style="margin-top:0">
        <div class="section-head"><h2 class="section-title">Recently played</h2></div>
        <div class="grid home-shelf" style={`--shelf-columns:${cardsPerRow}`}>
          <SkeletonRows kind="cards" count={cardsPerRow} />
        </div>
      </div>

      <div class="section home-shelf-section">
        <div class="section-head"><h2 class="section-title">Made for you</h2></div>
        <div class="grid home-shelf" style={`--shelf-columns:${cardsPerRow}`}>
          <SkeletonRows kind="cards" count={madeForYouInitialCount} seedOffset={cardsPerRow} />
        </div>
      </div>

      <div class="section">
        <div class="section-head"><h2 class="section-title">Your library</h2></div>
        <div class="grid">
          <SkeletonRows kind="cards" count={12} />
        </div>
      </div>
    {/if}
  {:else}
    {#if recentShelf.length}
      <div class="section home-shelf-section" style="margin-top:0">
        <div class="section-head"><h2 class="section-title">Recently played</h2></div>
        <div class="grid home-shelf" style={`--shelf-columns:${Math.max(2, recentShelf.length)}`}>
          {#each recentShelf as pl (pl.id)}{@render playlistCard(pl)}{/each}
        </div>
      </div>
    {/if}

    {#if madeForYou.length}
      <div class="section home-shelf-section">
        <div class="section-head">
          <h2 class="section-title">Made for you</h2>
          {#if canSeeAllMadeForYou}
            <button class="link-more" type="button" onclick={() => navigate("made-for-you")}>See all</button>
          {/if}
        </div>
        <div class="grid home-shelf" style={`--shelf-columns:${cardsPerRow}`}>
          {#each madeForYou as pl (pl.id)}{@render playlistCard(pl)}{/each}
        </div>
      </div>
    {/if}

    {#if uniqueLibrary.length}
      <div class="section" class:home-first={!recentShelf.length && !madeForYou.length}>
        <div class="section-head"><h2 class="section-title">Your library</h2></div>
        <div
          class="grid library-window"
          bind:this={libraryGrid}
          style:height={gridGeometry.height ? `${Math.max(0, gridRows * gridPitch - gridGeometry.gap)}px` : null}
          onfocusin={retainCardFocus}
          onfocusout={releaseCardFocus}
        >
          {#each renderedCards as entry (entry.card.id)}
            <div
              class="library-cell"
              data-library-card={entry.card.id}
              style:position={gridGeometry.height ? "absolute" : null}
              style:width={gridGeometry.height ? `${gridGeometry.width}px` : null}
              style:left={`${(entry.index % gridGeometry.columns) * (gridGeometry.width + gridGeometry.gap)}px`}
              style:top={`${Math.floor(entry.index / gridGeometry.columns) * gridPitch}px`}
            >
              {#if entry.card.id === "liked"}{@render likedCard(true)}
              {:else}{@render playlistCard(entry.card)}{/if}
            </div>
          {/each}
        </div>
      </div>
    {:else}
      <div class="section" style="margin-top:0">
        <div class="section-head"><h2 class="section-title">Your library</h2></div>
        <div class="grid">
          {#if !presentation.name}{@render likedCard(false)}{/if}
        </div>
        <p class="sub" style="margin-top:var(--s5)">No playlists yet — anything you save in Spotify shows up here.</p>
      </div>
    {/if}
  {/if}

  {#if error}<p class="inline-error" role="alert">{error}</p>{/if}
</DetailShell>

<style>
  .library-window { position: relative; overflow-anchor: none; }
  .library-cell { min-width: 0; }
  .grid.home-shelf { grid-template-columns: repeat(var(--shelf-columns), minmax(0, 1fr)); }
  .grid.home-shelf > :global(.card) { max-width: 300px; }
  .home-first { margin-top: 0; }
  @media (max-width: 620px) {
    .home-shelf { gap: var(--s4); }
  }
</style>
