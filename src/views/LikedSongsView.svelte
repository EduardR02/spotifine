<script>
  import { untrack } from "svelte";
  import { api, ui, session, sessionEpoch, watchSavedTracks, playback, isPlayingSource, togglePlay } from "../lib/state.svelte.js";
  import TrackList from "../components/TrackList.svelte";
  import Icon from "../components/Icon.svelte";
  import LikedMark from "../components/LikedMark.svelte";
  import DetailShell from "../components/DetailShell.svelte";
  import SkeletonRows from "../components/SkeletonRows.svelte";
  import { paletteFor } from "../lib/covertone.svelte.js";
  import { detailArtSize } from "../lib/layout.js";
  import { mergeLikedPage, applyLikedChange } from "../lib/liked-songs.js";

  const ROSE_TONE = paletteFor(21, 0.105);
  const artSize = $derived(detailArtSize(ui.paneWidth));

  // Keep `tracks` raw so Play hands IPC plain rows instead of deep Svelte proxies.
  class Collection {
    tracks = $state.raw([]);
    nextCursor = $state(null);
    loadedPages = 0;
    removed = new Set();
  }
  const collection = new Collection();
  const tracks = $derived(collection.tracks);
  const nextCursor = $derived(collection.nextCursor);
  const playingThis = $derived(isPlayingSource("liked"));
  let loading = $state(false);
  let error = $state("");
  let loadGeneration = 0;
  let changes = Promise.resolve();
  let pageRequest = null;

  async function loadPage(cursor = null, generation = loadGeneration) {
    if (loading) return;
    loading = true;
    error = "";
    try {
      await changes;
      if (generation !== loadGeneration) return;
      if (cursor != null) {
        cursor = nextCursor;
        if (cursor == null) return;
      }
      pageRequest = api.browseLikedSongs(cursor);
      const page = await pageRequest;
      if (generation !== loadGeneration) return;
      mergeLikedPage(collection, page);
    } catch (reason) {
      if (generation === loadGeneration) error = String(reason || "Could not load Liked Songs.");
    } finally {
      if (generation === loadGeneration) {
        pageRequest = null;
        loading = false;
      }
    }
  }

  function reloadCollection() {
    const generation = ++loadGeneration;
    collection.tracks = [];
    collection.loadedPages = 0;
    collection.removed.clear();
    changes = Promise.resolve();
    pageRequest = null;
    collection.nextCursor = null;
    loading = false;
    error = "";
    loadPage(null, generation);
  }

  $effect(() => {
    session.username;
    sessionEpoch();
    untrack(reloadCollection);
  });

  $effect(() => watchSavedTracks((change) => {
    const generation = loadGeneration;
    changes = Promise.all([changes, pageRequest?.catch(() => {})]).then(() =>
      applyLikedChange(collection, change, api, () => generation === loadGeneration))
      .catch((reason) => {
        if (generation === loadGeneration) error = String(reason || "Could not update Liked Songs.");
      });
  }));

  function playFrom(index) {
    if (tracks.length) api.playQueue(tracks, index, "liked").catch(() => {});
  }

  function playOrToggle() {
    if (playingThis) togglePlay();
    else if (tracks.length) api.playQueue(tracks, 0, "liked", { automaticStart: true }).catch(() => {});
  }
</script>

<DetailShell tone={ROSE_TONE} class="liked-page">
  <header class="liked-head detail-head">
    <LikedMark size={artSize} />
    <div class="liked-copy">
      <span class="tag saved">Your collection</span>
      <h1 class="detail-title">Liked Songs</h1>
      <p class="detail-meta">
        <span class="num">{tracks.length} loaded {tracks.length === 1 ? "song" : "songs"}</span>
        {#if nextCursor}<span class="sep">/</span><span>More available</span>{/if}
      </p>
    </div>
  </header>

  <div class="actions liked-actions">
    <button
      class="play-lg saved"
      title={playingThis ? (playback.playing ? "Pause" : "Resume") : "Play Liked Songs"}
      disabled={!tracks.length && !playingThis}
      onclick={playOrToggle}
    >
      <Icon name={playingThis && playback.playing ? "pause" : "play"} size={22} />
    </button>
  </div>

  {#if tracks.length}
    <div class="section liked-tracks">
      <TrackList {tracks} {playFrom} queueContext="liked" />
    </div>
  {:else if loading}
    <SkeletonRows count={10} class="liked-loading" />
  {:else if error}
    <div class="empty">
      <p class="h">Liked Songs unavailable</p><p class="sub">{error}</p>
      <div class="actions"><button class="pill" onclick={() => loadPage()}>Try again</button></div>
    </div>
  {:else}
    <div class="empty"><p class="h">No liked songs found.</p><p class="sub">Songs saved to your Spotify library will appear here.</p></div>
  {/if}

  {#if tracks.length && (nextCursor || loading || error)}
    <div class="liked-more">
      {#if error}<p class="inline-error" role="alert">{error}</p>{/if}
      {#if nextCursor}
        <button class="pill" disabled={loading} onclick={() => loadPage(nextCursor)}>
          {loading ? "Loading…" : "Load more"}
        </button>
      {/if}
    </div>
  {/if}
</DetailShell>
