<script>
  import { playback, api, navigate, togglePlay, session } from "../lib/state.svelte.js";
  import TrackList from "../components/TrackList.svelte";
  import Icon from "../components/Icon.svelte";
  import { formatTotalMs } from "../lib/time.js";
  import { occurrenceKeys } from "../lib/occurrence-keys.js";

  const queue = $derived(playback.queue);
  const rows = $derived(
    playback.current_index >= 0
      ? [playback.current_index, ...(playback.upcoming ?? [])]
      : (playback.upcoming ?? []),
  );
  const queueTracks = $derived(rows.map((qi) => queue[qi]));
  const queueKeys = $derived(occurrenceKeys(queue));
  const rowKeys = $derived(rows.map((qi) => queueKeys[qi]));
  const upNextCount = $derived(Math.max(0, rows.length - 1));
  const upNextTotal = $derived.by(() => {
    let ms = 0;
    for (let k = 1; k < rows.length; k++) ms += queue[rows[k]]?.duration_ms || 0;
    return formatTotalMs(ms);
  });

  function playAt(k) {
    const qi = rows[k];
    if (qi == null || queue[qi]?.unavailable) return;
    if (qi === playback.current_index) togglePlay();
    else api.playQueueIndex(qi).catch(() => {});
  }
</script>

<section class="view page">
  <div style="padding:var(--s4) 0 var(--s6)">
    <h1 class="page-title">Queue</h1>
    {#if rows.length}
      <p class="detail-meta" style="margin-top:var(--s3)">
        <span class="num">{upNextCount} {upNextCount === 1 ? "song" : "songs"} up next</span>
        <span class="sep">/</span><span class="num">{upNextTotal}</span>
        <span class="sep">/</span><span class="num">{queue.length} in the queue</span>
      </p>
      {#if playback.shuffle}
        <p class="shuffle-note">Shuffle is on, so this is the order it drew rather than the queue's.</p>
      {/if}
    {/if}
  </div>

  {#if rows.length}
    <TrackList
      class="queue"
      tracks={queueTracks}
      trackKeys={rowKeys}
      projectedCurrent={playback.current_index >= 0 ? 0 : -1}
      playFrom={playAt}
      queueContext={playback.context || "queue"}
      focusOwnerKey={`${playback.context ?? ""}\u0000${playback.output_device_id ?? ""}\u0000${session.username ?? ""}`}
      showAlbum={false}
      allowAddToPlaylist={false}
      showCachedMark={false}
      showArtistHead={false}
      trailingWidth="96px"
      playTitle="Play from here"
    >
      {#snippet rowActions(_track, k)}
        {@const qi = rows[k]}
        <span class="q-actions">
          {#if !playback.shuffle && k >= 1}
            <button
              title="Move up"
              disabled={k === 1}
              onclick={() => api.moveQueue(qi, rows[k - 1]).catch(() => {})}
            >
              <Icon name="chevron-up" size={15} />
            </button>
            <button
              title="Move down"
              disabled={k === rows.length - 1}
              onclick={() => api.moveQueue(qi, rows[k + 1]).catch(() => {})}
            >
              <Icon name="chevron-down" size={15} />
            </button>
          {/if}
          <button class="danger" title="Remove from queue" onclick={() => api.removeQueue(qi).catch(() => {})}>
            <Icon name="x" size={14} />
          </button>
        </span>
      {/snippet}
    </TrackList>
  {:else if queue.length}
    <div class="empty">
      <p class="h">Nothing is up next.</p>
      <p class="sub">Every track still in the queue is set to be skipped in automatic playback.</p>
    </div>
  {:else}
    <div class="empty">
      <p class="h">The queue is empty.</p>
      <p class="sub">Play music or an audio podcast, or add songs from a track menu.</p>
      <div class="actions">
        <button class="pill" onclick={() => navigate("library")}>
          <Icon name="library" size={14} />Go to your library
        </button>
      </div>
    </div>
  {/if}
</section>

<style>
  .shuffle-note { margin-top: var(--s2); font-size: var(--t-12); color: var(--fg-3); }
</style>
