<script>
  import {
    playback,
    api,
    navigate,
    togglePlay,
    session,
    library,
    detail,
    insertPlaylist,
    presentation,
    ui,
  } from "../lib/state.svelte.js";
  import TrackList from "../components/TrackList.svelte";
  import Icon from "../components/Icon.svelte";
  import { formatTotalMs } from "../lib/time.js";
  import { occurrenceKeys } from "../lib/occurrence-keys.js";
  import { planBlockReorderMoves, planCrossUpcomingMoves } from "../lib/track-selection.js";

  const queue = $derived(playback.queue);
  const currentIdx = $derived(
    playback.current_index >= 0 && playback.current_index < queue.length ? playback.current_index : -1,
  );
  const currentTrack = $derived(currentIdx >= 0 ? queue[currentIdx] : null);
  const upcomingRows = $derived((playback.upcoming ?? []).filter((qi) => qi >= 0 && qi < queue.length));
  const priorityCount = $derived(
    Math.min(Math.max(0, Number(playback.priority_count) || 0), upcomingRows.length),
  );
  const priorityRows = $derived(upcomingRows.slice(0, priorityCount));
  const backgroundRows = $derived(upcomingRows.slice(priorityCount));

  const queueKeys = $derived(occurrenceKeys(queue));
  const currentTracks = $derived(currentTrack ? [currentTrack] : []);
  const currentKeys = $derived(currentIdx >= 0 ? [queueKeys[currentIdx]] : []);
  const priorityTracks = $derived(priorityRows.map((qi) => queue[qi]));
  const priorityKeys = $derived(priorityRows.map((qi) => queueKeys[qi]));
  const backgroundTracks = $derived(backgroundRows.map((qi) => queue[qi]));
  const backgroundKeys = $derived(backgroundRows.map((qi) => queueKeys[qi]));

  const hasVisibleRows = $derived(currentIdx >= 0 || upcomingRows.length > 0);
  const upNextCount = $derived(upcomingRows.length);
  const upNextTotal = $derived.by(() => {
    let ms = 0;
    for (const qi of upcomingRows) ms += queue[qi]?.duration_ms || 0;
    return formatTotalMs(ms);
  });

  const savableUris = $derived.by(() => {
    const out = [];
    if (currentTrack?.uri?.startsWith("spotify:track:") && !currentTrack.unavailable) {
      out.push(currentTrack.uri);
    }
    for (const qi of upcomingRows) {
      const t = queue[qi];
      if (t?.uri?.startsWith("spotify:track:") && !t.unavailable) out.push(t.uri);
    }
    return out;
  });
  const canSavePlaylist = $derived(!presentation.name && !!session.username && savableUris.length > 0);

  const backgroundHeading = $derived.by(() => {
    const ctx = String(playback.context || backgroundTracks[0]?.context || "").trim();
    if (!ctx) return "Up next";
    if (ctx === "liked") return "Next from Liked Songs";
    const [kind, id] = ctx.split(":");
    if (kind === "playlist" && id) {
      const name = library.find((p) => p?.id === id)?.name || (detail.playlist?.id === id ? detail.playlist.name : "");
      return name ? `Next from ${name}` : "Next from playlist";
    }
    if (kind === "album" && id) {
      const sample = backgroundTracks.find((t) => t?.album_id === id) ?? (currentTrack?.album_id === id ? currentTrack : null);
      return sample?.album_name ? `Next from ${sample.album_name}` : "Next from album";
    }
    if (kind === "artist" && id) {
      const sample = backgroundTracks[0] ?? currentTrack;
      const name = sample?.artist_names?.[0];
      return name ? `Next from ${name}` : "Next from artist";
    }
    if (kind === "show" && id) {
      const sample = backgroundTracks[0] ?? currentTrack;
      return sample?.album_name ? `Next from ${sample.album_name}` : "Next from podcast";
    }
    if (kind === "radio") return "Next from Song Radio";
    return "Up next";
  });

  const focusOwner = $derived(
    `${playback.context ?? ""}\u0000${playback.output_device_id ?? ""}\u0000${session.username ?? ""}`,
  );

  function playQueueRow(qi) {
    if (qi == null || queue[qi]?.unavailable) return;
    if (qi === currentIdx) togglePlay();
    else api.playQueueIndex(qi).catch(() => {});
  }

  function handleCrossReorder(sourceOffset, from, targetOffset, slot) {
    if (sourceOffset === 0 && targetOffset > 0) {
      // Priority -> Background
      const to = Math.min(upcomingRows.length - 1, Math.max(0, priorityCount - 1) + slot);
      api.moveUpcoming(from, to, false).catch(() => {});
    } else if (sourceOffset > 0 && targetOffset === 0) {
      // Background -> Priority
      const fromPos = priorityCount + from;
      const to = Math.min(upcomingRows.length - 1, Math.max(0, slot));
      api.moveUpcoming(fromPos, to, true).catch(() => {});
    }
  }

  async function reorderUpcomingBatch(sectionOffset, sectionLen, fromIndices, rawSlot, targetPriority) {
    const moves = planBlockReorderMoves(sectionLen, fromIndices, rawSlot);
    for (const { from, to } of moves) {
      try {
        await api.moveUpcoming(sectionOffset + from, sectionOffset + to, targetPriority);
      } catch {
        break;
      }
    }
  }

  async function handleCrossReorderBatch(sourceOffset, sourceIndices, targetOffset, slot) {
    if ((sourceOffset === 0) === (targetOffset === 0)) return;
    const steps = planCrossUpcomingMoves({
      totalUpcoming: upcomingRows.length,
      priorityCount,
      sourceIndices,
      sourceIsPriority: sourceOffset === 0,
      targetSlot: slot,
    });
    for (const step of steps) {
      try {
        await api.moveUpcoming(step.from, step.to, step.targetPriority);
      } catch {
        break;
      }
    }
  }

  function removeBatchFromQueue(rows, indices) {
    const queueIndices = indices.map((i) => rows[i]).filter((qi) => qi != null && qi >= 0);
    if (!queueIndices.length) return Promise.resolve();
    return api.removeQueueBatch(queueIndices);
  }

  let saving = $state(false);
  let clearing = $state(false);

  async function saveQueueAsPlaylist() {
    if (saving || !canSavePlaylist) return;
    const uris = savableUris.slice();
    if (!uris.length) return;
    saving = true;
    try {
      const date = new Intl.DateTimeFormat(undefined, { month: "short", day: "numeric" }).format(new Date());
      const created = await api.createPlaylist(`Queue — ${date}`);
      insertPlaylist(created);
      for (let i = 0; i < uris.length; i += 100) {
        await api.addPlaylistTracks(created.id, uris.slice(i, i + 100));
      }
      navigate("playlist", created.id);
    } catch (reason) {
      ui.error = `Could not save queue as playlist. ${reason instanceof Error ? reason.message : String(reason ?? "")}`.trim();
    } finally {
      saving = false;
    }
  }

  async function clearAllUpcoming() {
    if (clearing || upNextCount === 0) return;
    clearing = true;
    try {
      await api.clearUpcoming(false);
    } catch (reason) {
      ui.error = `Could not clear queue. ${reason instanceof Error ? reason.message : String(reason ?? "")}`.trim();
    } finally {
      clearing = false;
    }
  }
</script>

<section class="view page">
  <div class="q-head">
    <div class="q-head-copy">
      <h1 class="page-title">Queue</h1>
      {#if hasVisibleRows}
        <p class="detail-meta q-meta">
          <span class="num">{upNextCount} {upNextCount === 1 ? "song" : "songs"} up next</span>
          {#if upNextCount > 0}
            <span class="sep">/</span><span class="num">{upNextTotal}</span>
          {/if}
          <span class="sep">/</span><span class="num">{queue.length} in the queue</span>
        </p>
      {/if}
    </div>
    {#if hasVisibleRows}
      <div class="q-head-actions">
        {#if canSavePlaylist}
          <button class="pill sm glass" disabled={saving} onclick={saveQueueAsPlaylist}>
            <Icon name="playlist-add" size={14} />{saving ? "Saving…" : "Save as playlist"}
          </button>
        {/if}
        <button class="pill sm warn" disabled={clearing || upNextCount === 0} onclick={clearAllUpcoming}>
          <Icon name="x" size={13} />Clear queue
        </button>
      </div>
    {/if}
  </div>

  {#if hasVisibleRows}
    {#if currentTrack}
      <div class="q-section q-now">
        <div class="q-section-head">
          <h2 class="q-section-label">Now playing</h2>
        </div>
        <TrackList
          class="queue"
          tracks={currentTracks}
          trackKeys={currentKeys}
          projectedCurrent={0}
          playFrom={() => togglePlay()}
          queueContext={currentTrack.context || playback.context || "queue"}
          focusOwnerKey={`now\u0000${focusOwner}`}
          showHead={false}
          disableWindowing={true}
          showAlbum={true}
          allowAddToPlaylist={true}
          showCachedMark={false}
          showArtistHead={false}
          selectable={false}
          playTitle="Play or pause"
        />
      </div>
    {/if}

    {#if priorityTracks.length}
      <div class="q-section">
        <div class="q-section-head">
          <h2 class="q-section-label">
            <span>Next in queue</span>
            <span class="q-section-count">{priorityTracks.length}</span>
          </h2>
          <button class="q-clear-link" onclick={() => api.clearUpcoming(true).catch(() => {})}>
            Clear
          </button>
        </div>
        <TrackList
          class="queue"
          tracks={priorityTracks}
          trackKeys={priorityKeys}
          projectedCurrent={-1}
          playFrom={(i) => playQueueRow(priorityRows[i])}
          queueContext={playback.context || "queue"}
          focusOwnerKey={`prio\u0000${focusOwner}`}
          showHead={false}
          disableWindowing={priorityTracks.length < 40}
          showAlbum={true}
          allowAddToPlaylist={true}
          showCachedMark={false}
          showArtistHead={false}
          playTitle="Play now"
          selectPrimary={true}
          onReorder={(from, to) => api.moveUpcoming(from, to).catch(() => {})}
          onReorderBatch={(indices, slot) => reorderUpcomingBatch(0, priorityTracks.length, indices, slot, true)}
          reorderGroup="queue-upcoming"
          groupOffset={0}
          onCrossReorder={(from, targetOffset, slot) => handleCrossReorder(0, from, targetOffset, slot)}
          onCrossReorderBatch={(indices, targetOffset, slot) => handleCrossReorderBatch(0, indices, targetOffset, slot)}
          onRemoveFromQueue={(_track, i) => api.removeQueue(priorityRows[i]).catch(() => {})}
          onRemoveBatchFromQueue={(indices) => removeBatchFromQueue(priorityRows, indices)}
        />
      </div>
    {/if}

    {#if backgroundTracks.length}
      <div class="q-section">
        <div class="q-section-head">
          <h2 class="q-section-label">
            <span class="q-section-title-text">{backgroundHeading}</span>
            <span class="q-section-count">{backgroundTracks.length}</span>
          </h2>
          {#if playback.shuffle}
            <span class="q-shuffle-note"><Icon name="shuffle" size={12} />Shuffled order</span>
          {/if}
        </div>
        <TrackList
          class="queue"
          tracks={backgroundTracks}
          trackKeys={backgroundKeys}
          projectedCurrent={-1}
          playFrom={(i) => playQueueRow(backgroundRows[i])}
          queueContext={playback.context || "queue"}
          focusOwnerKey={`bg\u0000${focusOwner}`}
          showHead={false}
          showAlbum={true}
          allowAddToPlaylist={true}
          showCachedMark={false}
          showArtistHead={false}
          playTitle="Play from here"
          selectPrimary={priorityTracks.length === 0}
          onReorder={(from, to) => api.moveUpcoming(priorityCount + from, priorityCount + to).catch(() => {})}
          onReorderBatch={(indices, slot) => reorderUpcomingBatch(priorityCount, backgroundTracks.length, indices, slot, false)}
          reorderGroup="queue-upcoming"
          groupOffset={priorityCount}
          onCrossReorder={(from, targetOffset, slot) => handleCrossReorder(priorityCount, from, targetOffset, slot)}
          onCrossReorderBatch={(indices, targetOffset, slot) => handleCrossReorderBatch(priorityCount, indices, targetOffset, slot)}
          onRemoveFromQueue={(_track, i) => api.removeQueue(backgroundRows[i]).catch(() => {})}
          onRemoveBatchFromQueue={(indices) => removeBatchFromQueue(backgroundRows, indices)}
        />
      </div>
    {/if}
  {:else if queue.length}
    <div class="empty">
      <p class="h">Nothing is up next.</p>
      <p class="sub">All remaining tracks are set to be skipped.</p>
    </div>
  {:else}
    <div class="empty">
      <p class="h">The queue is empty.</p>
      <p class="sub">Play a song or add one from any track menu.</p>
      <div class="actions">
        <button class="pill glass" onclick={() => navigate("library")}>
          <Icon name="library" size={14} />Go to your library
        </button>
      </div>
    </div>
  {/if}
</section>

<style>
  .q-head {
    display: flex; align-items: flex-end; justify-content: space-between; gap: var(--s4);
    flex-wrap: wrap; padding: var(--s4) 0 var(--s6);
  }
  .q-head-copy { min-width: 0; }
  .q-meta { margin-top: var(--s3); }
  .q-head-actions { display: flex; align-items: center; gap: var(--s2); flex-wrap: wrap; }
  .q-section { margin-top: var(--s6); }
  .q-section.q-now { margin-top: 0; }
  .q-section-head {
    display: flex; align-items: center; justify-content: space-between; gap: var(--s4);
    padding: 0 var(--s3) var(--s2); margin-bottom: var(--s1);
    border-bottom: 1px solid var(--line);
  }
  .q-section-label {
    display: flex; align-items: center; gap: var(--s2); min-width: 0;
    font-family: var(--font-small); font-size: var(--t-caps); font-weight: var(--w-semi);
    letter-spacing: var(--track-caps); text-transform: uppercase; color: var(--fg-2);
  }
  .q-section-title-text { overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
  .q-section-count {
    flex: none;
    display: inline-flex; align-items: center; justify-content: center;
    min-width: 20px; height: 18px; padding: 0 6px; border-radius: var(--rf);
    background: linear-gradient(180deg, rgba(255, 255, 255, 0.08), rgba(255, 255, 255, 0.03));
    box-shadow: inset 0 0 0 1px rgba(255, 255, 255, 0.11), inset 0 1px 0 rgba(255, 255, 255, 0.14);
    font-family: var(--font-number); font-size: 10.5px; line-height: 1;
    font-weight: var(--w-med); letter-spacing: 0; text-transform: none; color: var(--fg-2);
  }
  .q-clear-link {
    flex: none;
    display: inline-flex; align-items: center; justify-content: center;
    height: 24px; padding: 0 10px; border-radius: var(--rf);
    background: linear-gradient(180deg, rgba(255, 255, 255, 0.08), rgba(255, 255, 255, 0.03));
    box-shadow: inset 0 0 0 1px rgba(255, 255, 255, 0.11), inset 0 1px 0 rgba(255, 255, 255, 0.14);
    font-family: var(--font-small); font-size: var(--t-11); font-weight: var(--w-med);
    color: var(--fg-1);
    transition: color var(--d1) var(--ease), background var(--d1) var(--ease), box-shadow var(--d1) var(--ease);
  }
  .q-clear-link:hover {
    color: var(--love);
    background: linear-gradient(
      180deg,
      color-mix(in srgb, var(--love) 20%, rgba(255, 255, 255, 0.05)),
      color-mix(in srgb, var(--love) 10%, transparent)
    );
    box-shadow:
      inset 0 0 0 1px color-mix(in srgb, var(--love) 40%, transparent),
      inset 0 1px 0 rgba(255, 255, 255, 0.12);
  }
  .q-shuffle-note {
    flex: none; display: inline-flex; align-items: center; gap: 5px;
    height: 22px; padding: 0 9px; border-radius: var(--rf);
    background: linear-gradient(180deg, rgba(255, 255, 255, 0.07), rgba(255, 255, 255, 0.025));
    box-shadow: inset 0 0 0 1px rgba(255, 255, 255, 0.09), inset 0 1px 0 rgba(255, 255, 255, 0.12);
    font-family: var(--font-small); font-size: var(--t-11); color: var(--fg-2);
  }
</style>
