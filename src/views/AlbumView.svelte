<script>
  import { detail, api, ui, retryDetail, playback, isPlayingSource, togglePlay } from "../lib/state.svelte.js";
  import TrackList from "../components/TrackList.svelte";
  import Cover from "../components/Cover.svelte";
  import Icon from "../components/Icon.svelte";
  import ArtistLinks from "../components/ArtistLinks.svelte";
  import DetailShell, { shuffleQueue } from "../components/DetailShell.svelte";
  import SkeletonRows from "../components/SkeletonRows.svelte";
  import { coverTone } from "../lib/covertone.svelte.js";
  import { spotifyLink } from "../lib/spotify-link.js";
  import HeaderMenu from "../components/HeaderMenu.svelte";
  import CopyLinkItem from "../components/CopyLinkItem.svelte";
  import { formatTotal } from "../lib/time.js";
  import { detailArtSize } from "../lib/layout.js";

  const album = $derived(detail.album);
  const artSize = $derived(detailArtSize(ui.paneWidth));
  const tracks = $derived(album?.tracks ?? []);
  const source = $derived(`album:${album?.id ?? ""}`);
  const playingThis = $derived(isPlayingSource(source));
  const artistIds = $derived(album?.artist_ids ?? []);
  const artistFallbackId = $derived(artistIds[0] || tracks[0]?.artist_id || "");
  const tone = $derived(coverTone(album?.cover_url ?? "", album?.id ?? ""));

  let shuffleBusy = $state(false);
  let actionError = $state("");
  $effect(() => {
    album?.id;
    actionError = "";
    shuffleBusy = false;
  });

  function playFrom(i) {
    if (tracks.length) api.playQueue(tracks, i, source).catch(() => {});
  }

  function playOrToggle() {
    if (playingThis) togglePlay();
    else if (tracks.length) api.playQueue(tracks, 0, source, { automaticStart: true }).catch(() => {});
  }

  async function shufflePlay() {
    if (!tracks.length || shuffleBusy) return;
    const id = album?.id ?? "";
    shuffleBusy = true;
    actionError = "";
    try {
      await shuffleQueue(tracks, `album:${id}`);
    } catch (reason) {
      if (album?.id === id) actionError = String(reason || "Could not shuffle this album.");
    } finally {
      if (album?.id === id) shuffleBusy = false;
    }
  }
</script>

<DetailShell
  {tone}
  ready={!!album}
  error={detail.error}
  tag="Album"
  {artSize}
  errorHeading="This release could not be loaded."
  onRetry={retryDetail}
  showLibraryBack
  loadingActions
>
  {#snippet loadingBody()}
    <SkeletonRows count={8} art={false} style="margin-top:var(--s6)" />
  {/snippet}

  <header class="detail-head">
    <Cover src={album.cover_url} id={album.id} name={album.name} size={artSize} lg raised />
    <div>
      <span class="tag">Album</span>
      <h1 class="detail-title">{album.name}</h1>
      <p class="detail-meta">
        <ArtistLinks class="who" names={album.artist_names} ids={artistIds} id={artistFallbackId} />
        {#if album.year}<span class="sep">/</span><span class="num">{album.year}</span>{/if}
        <span class="sep">/</span><span class="num">{tracks.length} songs</span>
        {#if tracks.length}<span class="sep">/</span><span class="num">{formatTotal(tracks)}</span>{/if}
      </p>
      <div class="actions">
        <button class="play-lg" title={playingThis ? (playback.playing ? "Pause" : "Resume") : "Play"} onclick={playOrToggle} disabled={!tracks.length && !playingThis}>
          <Icon name={playingThis && playback.playing ? "pause" : "play"} size={22} />
        </button>
        <button class="btn-round lg" title="Shuffle" aria-label="Shuffle" aria-busy={shuffleBusy} onclick={shufflePlay} disabled={!tracks.length || shuffleBusy}>
          <Icon name="shuffle" size={20} />
        </button>
        <HeaderMenu label="Album actions">
          {#snippet children(close)}
            <CopyLinkItem link={spotifyLink("album", album?.id)} {close} />
          {/snippet}
        </HeaderMenu>
        {#if actionError}<span class="inline-error" role="alert">{actionError}</span>{/if}
      </div>
    </div>
  </header>

  {#if tracks.length}
    <div style="margin-top:var(--s6)">
      <TrackList {tracks} {playFrom} showAlbum={false} showArt={false} showPlays queueContext={source} />
    </div>
  {:else}
    <div class="empty">
      <p class="h">No tracks on this release.</p>
      <p class="sub">Nothing came back from the engine for this album.</p>
    </div>
  {/if}
</DetailShell>
