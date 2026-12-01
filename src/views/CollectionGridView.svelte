<script>
  import {
    detail,
    library,
    mergePersonalizedPlaylists,
    navigate,
    navigateArtist,
    route,
  } from "../lib/state.svelte.js";
  import { createCataloguePaging, sentinelLoader } from "../lib/discography.svelte.js";
  import { playAlbumById, playPlaylistById, cardPlay } from "../lib/play.js";
  import { coverTone } from "../lib/covertone.svelte.js";
  import { artistPlaylistCollections, playlistSubtitle } from "../lib/artist.js";
  import DetailShell from "../components/DetailShell.svelte";
  import MediaCard from "../components/MediaCard.svelte";
  import SkeletonRows from "../components/SkeletonRows.svelte";
  import PagedFooter from "../components/PagedFooter.svelte";
  import Icon from "../components/Icon.svelte";

  /** Unified full-collection grid view for Made for you, Fans also like, Artist playlists, Discovered on, and Appears On. */
  const mode = $derived(route.name);
  const isMfy = $derived(mode === "made-for-you");
  const isFans = $derived(mode === "fans-also-like");
  const isAppears = $derived(mode === "appears-on");
  const isPlaylists = $derived(mode === "artist-playlists" || mode === "discovered-on");

  const artist = $derived(detail.artist);
  const collections = $derived(artistPlaylistCollections(artist?.overview ?? null));
  const mfyPlaylists = $derived(isMfy ? mergePersonalizedPlaylists(library) : []);
  const appearsOnCount = $derived(artist?.release_counts?.appears_on ?? 0);

  const title = $derived(
    isMfy ? "Made for you"
    : isFans ? "Fans also like"
    : isAppears ? "Appears On"
    : mode === "discovered-on" ? "Discovered on"
    : "Artist playlists",
  );

  const tone = $derived.by(() => {
    if (isMfy) {
      const pl = mfyPlaylists[0];
      return coverTone(pl?.cover_url || pl?.cover_urls, pl?.id || "made-for-you");
    }
    return coverTone(artist?.cover_url || "", artist?.id || "");
  });

  const busy = $state({ id: "" });
  let playError = $state("");
  let sentinel = $state(null);

  const APPEARS_TYPES = ["appears_on"];
  const paging = createCataloguePaging({
    getId: () => (isAppears ? (artist?.id ?? "") : ""),
    releaseTypes: () => APPEARS_TYPES,
    pageSize: 6,
    mayLoad: () => isAppears && !!appearsOnCount,
    seedTotal: () => appearsOnCount,
    errorMessage: "Could not load Appears On.",
  });

  $effect(() => {
    if (isAppears) paging.reset();
  });

  $effect(() => {
    route.name; route.id; artist?.id;
    busy.id = "";
    playError = "";
  });

  $effect(() => {
    if (!isAppears) return;
    paging.releases.length;
    return sentinelLoader(sentinel, () => paging.loadNext());
  });

  const items = $derived(
    isMfy ? mfyPlaylists
    : isFans ? (artist?.overview?.related_artists ?? [])
    : isAppears ? paging.releases
    : mode === "discovered-on" ? collections.discovered
    : collections.artist,
  );
  const badgeCount = $derived(isAppears ? appearsOnCount : isMfy ? 0 : items.length);

  async function playItem(id, album = false) {
    if (busy.id) return;
    const key = `${route.name}:${route.id ?? ""}`;
    playError = "";
    playError = await cardPlay(
      busy,
      id,
      () => (album ? playAlbumById(id) : playPlaylistById(id)),
      album ? "Could not play this release." : "Could not play this playlist.",
      () => key === `${route.name}:${route.id ?? ""}`,
    );
  }
</script>

<DetailShell {tone} soft class={isMfy ? "" : "aux-page"}>
  {#if isMfy || artist}
    <header class={isMfy ? "mfy-head" : "aux-head"}>
      {#if isMfy}
        <button class="link-more mfy-back" type="button" onclick={() => navigate("library")}>
          <Icon name="back" size={13} /> Home
        </button>
        <h1 class="page-title">{title}</h1>
        <p class="sub">Your personalized mixes and weekly picks.</p>
      {:else}
        <button class="page-back" onclick={() => navigateArtist(artist.id, artist.name)}>
          <Icon name="back" size={13} />{artist.name}
        </button>
        <div class="aux-title-row">
          <h1 class="page-title">{title}</h1>
          {#if badgeCount || isAppears}<span class="section-count tnum">{badgeCount}</span>{/if}
        </div>
      {/if}
    </header>

    {#if items.length}
      <div class="grid" class:aux-grid={!isMfy} class:mfy-section={isMfy}>
        {#each items as item (item.id)}
          {#if isFans}
            <MediaCard
              class="artist-card"
              id={item.id}
              name={item.name}
              sub="Artist"
              src={item.cover_url}
              circle
              onOpen={() => navigateArtist(item.id, item.name)}
            />
          {:else if isAppears}
            <MediaCard
              id={item.id}
              name={item.name}
              sub={[item.year || null, "Appears on"].filter(Boolean).join(" · ")}
              src={item.cover_url}
              onOpen={() => navigate("album", item.id)}
              onPlay={() => playItem(item.id, true)}
              playDisabled={!!busy.id}
              playBusy={busy.id === item.id}
            />
          {:else}
            <MediaCard
              id={item.id}
              name={item.name}
              sub={playlistSubtitle(item)}
              src={item.cover_url}
              srcs={item.cover_urls ?? []}
              onOpen={() => navigate("playlist", item.id)}
              onPlay={() => playItem(item.id, false)}
              playDisabled={!!busy.id}
              playBusy={busy.id === item.id}
            />
          {/if}
        {/each}
      </div>
    {:else if isAppears && paging.loading}
      <div class="grid aux-grid" aria-hidden="true">
        <SkeletonRows kind="cards" count={3} />
      </div>
    {:else if !isAppears || !paging.error}
      <div class="empty" class:mfy-empty={isMfy}>
        {#if isMfy}
          <p class="h">No personalized playlists yet.</p>
          <p class="sub">Your Spotify mixes will appear here when they are available.</p>
          <div class="actions">
            <button class="pill" type="button" onclick={() => navigate("library")}>Back to Home</button>
          </div>
        {:else if isFans}
          <p class="h">No related artists in this profile.</p>
          <p class="sub">Fans also like is only shown when Spotify supplies the related-artist list.</p>
        {:else if isAppears}
          <p class="h">No Appears On releases are available.</p>
          <p class="sub">Spotify did not return release summaries for this artist.</p>
        {:else}
          <p class="h">No {title.toLowerCase()} in this profile.</p>
          <p class="sub">This collection is only shown when Spotify supplies playlist references.</p>
        {/if}
      </div>
    {/if}

    {#if isAppears}
      <PagedFooter
        bind:sentinel
        loading={paging.loading}
        count={paging.releases.length}
        total={paging.total}
        hasMore={paging.nextOffset != null}
        error={paging.error}
        onLoadMore={() => paging.loadNext()}
      />
    {/if}
    {#if playError}<p class="inline-error" role="alert">{playError}</p>{/if}
  {:else if detail.error}
    <header class="aux-head">
      <div class="aux-title-row"><h1 class="page-title">{title}</h1></div>
    </header>
    <div class="empty failed">
      <p class="h">This artist could not be loaded.</p>
      <p class="why">{detail.error}</p>
    </div>
  {:else}
    <header class="aux-head" aria-hidden="true">
      <span class="skeleton line sm"></span>
      <span class="skeleton line lg" style="height:40px;width:min(340px,60%)"></span>
    </header>
  {/if}
</DetailShell>

<style>
  :global(.aux-page) { padding-top: var(--s5); }
  .aux-head { padding: var(--s2) 0 var(--s6); }
  .aux-title-row { display: flex; align-items: baseline; gap: var(--s3); margin-top: var(--s3); }
  .aux-grid { grid-template-columns: repeat(auto-fill, minmax(158px, 1fr)); }
  .aux-grid :global(.artist-card) { width: 100%; }
  .aux-grid :global(.artist-card .card-art) { --tile: 170px; }
  .mfy-head { padding: var(--s3) 0 var(--s2); }
  .mfy-back { margin-bottom: var(--s4); }
  .mfy-section { margin-top: var(--s7); }
  .mfy-empty { margin-top: var(--s9); }
</style>
