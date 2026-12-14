<script>
  import { tick, untrack } from "svelte";
  import {
    api,
    navigate,
    navigateArtist,
    playback,
    isPlayingSource,
    togglePlay,
    writablePlaylists,
    promotePlaylist,
    openCredits,
    ui,
    openTrackEditor,
    isCached,
    session,
    sessionEpoch,
    presentation,
  } from "../lib/state.svelte.js";
  import Icon from "./Icon.svelte";
  import Cover from "./Cover.svelte";
  import Menu, { placeAnchoredPopover, placeSubmenuPopover } from "./Menu.svelte";
  import CopyLinkItem from "./CopyLinkItem.svelte";
  import ArtistLinks from "./ArtistLinks.svelte";
  import { personalConnected, setLiked } from "../lib/personal.svelte.js";
  import { formatTime } from "../lib/time.js";
  import { spotifyLink } from "../lib/spotify-link.js";
  import { observeStuck } from "../lib/sticky.js";
  import { createRowWindow, collectIndices } from "../lib/virtual.svelte.js";
  import { scrollbar } from "../lib/scrollbar.js";
  import { vuMeter } from "../lib/vu-meter.js";
  import { coverTone } from "../lib/covertone.svelte.js";
  import { frame } from "../lib/window-frame.svelte.js";
  import { pressTrack, justDragged, registerReorderZone, trackDrag } from "../lib/dnd.svelte.js";
  import { occurrenceKeys, occurrences } from "../lib/occurrence-keys.js";

  let {
    tracks = [],
    trackKeys = null,
    projectedCurrent = null,
    playFrom,
    showAlbum = true,
    showArt = true,
    showHead = true,
    playlistId = null,
    excludedTrackIds = null,
    onSetExcluded = null,
    queueContext = null,
    showAdded = false,
    showPlays = false,
    allowAddToPlaylist = true,
    disableWindowing = false,
    nearbyWindow = false,
    layoutKey = null,
    sortKey = null,
    sortDirection = "asc",
    onSort = null,
    rowActionLabel = null,
    onRowAction = null,
    rowActionDisabled = null,
    onReorder = null,
    reorderGroup = null,
    groupOffset = 0,
    onCrossReorder = null,
    onRemoveFromQueue = null,
    rowActions = null,
    trailingWidth = null,
    playTitle = "Play",
    showCachedMark = true,
    showArtistHead = true,
    focusOwnerKey = null,
    class: extraClass = "",
  } = $props();

  const queueSource = $derived(
    String(queueContext || (playlistId ? `playlist:${playlistId}` : "")).trim(),
  );

  // Per-playlist skip projection (page-owned).
  const skipsTracked = $derived(!!playlistId && Array.isArray(excludedTrackIds));
  const skippedIds = $derived.by(() => new Set(skipsTracked ? excludedTrackIds.map(String) : []));
  const SKIP_HELP = "Skipped when this playlist advances. You can still play it directly.";
  const rowSkipped = (track) => !!track?.id && skippedIds.has(String(track.id));

  // Drag source & reorder target.
  const canReorder = $derived(!!onReorder);
  const canAddToPlaylist = $derived(allowAddToPlaylist && !presentation.name && writablePlaylists().length > 0);
  const dragEnabled = $derived(tracks.length > 0);
  const zoneEl = $derived(bodyEl);
  const engaged = $derived(trackDrag.active && !!zoneEl && trackDrag.listEl === zoneEl);
  const sameListEngaged = $derived(engaged && trackDrag.sourceListEl === zoneEl);

  function rowDragTransform(i) {
    if (!sameListEngaged || !canReorder || trackDrag.slot < 0) return null;
    const from = trackDrag.sourceIndex;
    if (i === from) return null;
    if (i > from && i <= trackDrag.slot) return "translateY(calc(var(--row-h) * -1))";
    if (i < from && i >= trackDrag.slot) return "translateY(var(--row-h))";
    return null;
  }

  const rowIsSource = (i) => trackDrag.active && !!zoneEl && trackDrag.sourceListEl === zoneEl && canReorder && trackDrag.sourceIndex === i;

  const insertion = $derived.by(() => {
    if (!engaged || !canReorder || trackDrag.slot < 0) return null;
    if (sameListEngaged && trackDrag.slot === trackDrag.sourceIndex) return null;
    return trackDrag.slot * ROW_H;
  });

  $effect(() => {
    if (!zoneEl) return;
    queueSource; playlistId; session.username; sortKey; sortDirection; tracks; trackKeys; reorderGroup; groupOffset;
    return registerReorderZone(zoneEl, () => ({
      length: tracks.length,
      source: `${queueSource}\u0000${playlistId ?? ""}\u0000${sessionEpoch()}`,
      reorderGroup: reorderGroup ? `${reorderGroup}\u0000${sessionEpoch()}` : null,
      groupOffset,
      canReorder: !!onReorder,
      indexOf: occurrenceIndex,
      run: onReorder,
      runCross: onCrossReorder,
    }));
  });

  function onBodyPointerDown(event) {
    if (!dragEnabled) return;
    if (event.target.closest("button, a, input, textarea")) return;
    const row = event.target.closest(".tl-row");
    if (!row) return;
    const index = Number(row.dataset.i);
    if (row.dataset.rowKey !== rowKeys[index]) return;
    const uri = tracks[index]?.uri ?? "";
    if (!uri.startsWith("spotify:track:") && !uri.startsWith("spotify:episode:")) return;
    pressTrack({
      event,
      rowEl: row,
      ownerEl: zoneEl,
      source: `${queueSource}\u0000${playlistId ?? ""}\u0000${sessionEpoch()}`,
      reorderGroup: reorderGroup ? `${reorderGroup}\u0000${sessionEpoch()}` : null,
      queueSource,
      occurrence: rowKeys[index],
      multiplicity: keyMultiplicity(rowKeys[index]),
      index,
      track: tracks[index],
      playlistId: playlistId ?? null,
    });
  }

  // Responsive column template computed from the same booleans that render the cells.
  const COL = { idx: "28px", art: "36px", plays: "108px", time: "52px", more: "28px" };
  const NEEDS = { album: 640, added: 544, plays: 540, art: 430 };
  const pane = $derived(ui.paneWidth || 1200);
  const colArt = $derived(showArt && pane >= NEEDS.art);
  const colAlbum = $derived(showAlbum && pane >= NEEDS.album);
  const colAdded = $derived(showAdded && pane >= NEEDS.added);
  const colPlays = $derived(showPlays && pane >= NEEDS.plays);
  const dense = $derived(pane < 780);

  const cols = $derived.by(() => {
    const list = [COL.idx];
    if (colArt) list.push(COL.art);
    list.push((colAlbum || colAdded) ? "minmax(0, 2.2fr)" : "minmax(0, 1fr)");
    if (colAlbum) list.push("minmax(0, 1.6fr)");
    if (colAdded) list.push("minmax(84px, 0.8fr)");
    if (colPlays) list.push(COL.plays);
    list.push(COL.time, trailingWidth ?? (rowActionLabel ? "56px" : onRemoveFromQueue ? "60px" : COL.more));
    return list.join(" ");
  });

  const addedDateFormatter = new Intl.DateTimeFormat(undefined, { year: "numeric", month: "short", day: "numeric" });
  const playCountFormatter = new Intl.NumberFormat();

  function formatAddedAt(value) {
    const ts = Number(value);
    if (!Number.isFinite(ts) || ts <= 0) return "—";
    const date = new Date(ts);
    return Number.isFinite(date.getTime()) ? addedDateFormatter.format(date) : "—";
  }

  function formatPlayCount(value) {
    const count = Number(value);
    return Number.isFinite(count) && count > 0 ? playCountFormatter.format(count) : "";
  }

  function sortAriaLabel(key, label) {
    if (sortKey !== key) return `Sort by ${label}`;
    return `Sort by ${label}, currently ${sortDirection === "asc" ? "ascending" : "descending"}`;
  }

  // Shared context menu state (one instance per table).
  const MENU_MAX_H = 296;
  const MENU_W = 264;
  const menu = $state({
    open: false, x: 0, top: null, bottom: null, maxH: 0,
    track: null, index: -1, generation: 0, epoch: -1,
    editDefined: false, editEnabled: false, editLoading: false, editError: "",
    skipPending: false, skipError: "", anchor: null, liked: null, likeBusy: false,
  });
  let menuRow = null; // Plain row object for identity checks against $state.raw tracks.
  let menuEl = $state(null);
  const picker = $state({ open: false, x: 0, top: null, bottom: null, maxH: 0, track: null, trigger: null });
  const goToMenu = $state({ open: false, x: 0, top: null, bottom: null, maxH: 0, trigger: null });

  const menuIsTrack = $derived(!!menu.track?.uri?.startsWith("spotify:track:"));
  const menuIsEpisode = $derived(!!menu.track?.uri?.startsWith("spotify:episode:"));
  const menuLink = $derived(spotifyLink(menuIsEpisode ? "episode" : "track", menu.track?.id || menu.track?.uri));
  const menuHasGoTo = $derived(menuIsTrack || (menuIsEpisode && !!menu.track?.album_id));
  const menuHasGroup2 = $derived(menuIsTrack && (canAddToPlaylist || personalConnected()));
  const menuHasGroup3 = $derived(menuIsTrack);
  const menuHasGroup4 = $derived(menuHasGoTo || !!menuLink);

  function closeMenus(returnFocus = false) {
    const menuHadFocus = !!menuEl?.contains(document.activeElement);
    menu.generation += 1;
    menu.open = false;
    picker.open = false;
    goToMenu.open = false;
    if (returnFocus && menuHadFocus) {
      const anchor = menu.anchor;
      queueMicrotask(() => {
        if (anchor?.isConnected) anchor.focus();
      });
    }
  }

  let menuTracks;
  let menuPlaylistId;
  let menuSession;
  $effect(() => {
    if (tracks === menuTracks && playlistId === menuPlaylistId && session.username === menuSession) return;
    menuTracks = tracks;
    menuPlaylistId = playlistId;
    menuSession = session.username;
    if (menu.open || picker.open || goToMenu.open) untrack(closeMenus);
  });

  $effect(() => () => { menu.generation += 1; });

  const currentRow = $derived.by(() => {
    if (projectedCurrent !== null) return projectedCurrent;
    const uri = playback.current_uri;
    if (!uri || !isPlayingSource(queueSource)) return -1;
    const i = playback.current_index;
    if (i >= 0 && i < tracks.length && tracks[i]?.uri === uri) return i;
    return tracks.findIndex((t) => t.uri === uri);
  });

  function onRowDblClick(e, i) {
    if (justDragged() || e.target?.closest?.("button, a")) return;
    onPlayIconClick(i);
  }

  function onPlayIconClick(i) {
    if (tracks[i]?.unavailable) return;
    if (i === currentRow) togglePlay();
    else playFrom(i);
  }

  function menuTargetCurrent(generation, sourcePlaylist, track, index) {
    return (
      menu.open &&
      menu.generation === generation &&
      menu.epoch === sessionEpoch() &&
      playlistId === sourcePlaylist &&
      menuRow === track &&
      menu.index === index &&
      tracks[index] === track
    );
  }

  function openRowMenu(e, track, i) {
    e.stopPropagation();
    if (menu.open && menu.index === i) {
      closeMenus();
      return;
    }
    const generation = ++menu.generation;
    const sourcePlaylist = playlistId;
    const placed = placeAnchoredPopover(e.currentTarget.getBoundingClientRect(), MENU_MAX_H, { width: MENU_W });
    Object.assign(menu, placed, {
      open: true, anchor: e.currentTarget, track, epoch: sessionEpoch(), index: i,
      skipPending: false, skipError: "", editError: "", liked: null, likeBusy: false,
      editDefined: false, editEnabled: false,
    });
    menuRow = track;
    picker.open = false;
    goToMenu.open = false;
    const isTrack = !!track?.uri?.startsWith("spotify:track:");
    if (personalConnected() && isTrack) {
      api.getTrackPlaylists(track.uri)
        .then((refs) => {
          if (menuTargetCurrent(generation, sourcePlaylist, track, i)) {
            menu.liked = (refs ?? []).some((ref) => ref.id === "liked");
          }
        })
        .catch(() => {});
    }
    menu.editLoading = !!sourcePlaylist && isTrack;
    if (menu.editLoading && track?.id) {
      api.getTrackEdit(track.id, sourcePlaylist)
        .then((status) => {
          if (!menuTargetCurrent(generation, sourcePlaylist, track, i)) return;
          menu.editDefined = !!status?.definition;
          menu.editEnabled = !!status?.enabled;
        })
        .catch((reason) => {
          if (menuTargetCurrent(generation, sourcePlaylist, track, i)) {
            menu.editError = String(reason || "Could not load edit status.");
          }
        })
        .finally(() => {
          if (menuTargetCurrent(generation, sourcePlaylist, track, i)) menu.editLoading = false;
        });
    }
  }

  async function toggleLiked() {
    const { track, liked, generation } = menu;
    if (!track?.uri || liked === null || menu.likeBusy) return;
    menu.likeBusy = true;
    try {
      await setLiked([track.uri], !liked);
      if (menu.open && menu.generation === generation) menu.liked = !liked;
    } catch (reason) {
      ui.error = `Could not ${liked ? "remove from" : "save to"} Liked Songs. ${reason instanceof Error ? reason.message : String(reason ?? "")}`.trim();
    } finally {
      if (menu.generation === generation) menu.likeBusy = false;
    }
  }

  async function toggleEditedVersion() {
    if (!playlistId || !menu.track?.id || !menu.editDefined || menu.editLoading) return;
    const { generation, index } = menu;
    const sourcePlaylist = playlistId;
    const track = menuRow;
    const enabled = !menu.editEnabled;
    menu.editLoading = true;
    menu.editError = "";
    try {
      await api.setPlaylistTrackEditEnabled(sourcePlaylist, track.id, enabled);
      if (menuTargetCurrent(generation, sourcePlaylist, track, index)) menu.editEnabled = enabled;
    } catch (reason) {
      if (menuTargetCurrent(generation, sourcePlaylist, track, index)) {
        menu.editError = String(reason || "Could not update this playlist.");
      }
    } finally {
      if (menuTargetCurrent(generation, sourcePlaylist, track, index)) menu.editLoading = false;
    }
  }

  async function toggleRowSkip() {
    const track = menuRow;
    if (!skipsTracked || !onSetExcluded || !track?.id || !playlistId || menu.skipPending) return;
    const id = String(track.id);
    const { generation, index } = menu;
    const sourcePlaylist = playlistId;
    menu.skipPending = true;
    menu.skipError = "";
    try {
      await onSetExcluded(id, !skippedIds.has(id));
    } catch (reason) {
      if (menuTargetCurrent(generation, sourcePlaylist, track, index)) {
        menu.skipError = String(reason || "Could not update this playlist.");
      }
      return;
    } finally {
      if (menuTargetCurrent(generation, sourcePlaylist, track, index)) menu.skipPending = false;
    }
    if (menuTargetCurrent(generation, sourcePlaylist, track, index)) closeMenus();
  }

  function openPicker(e) {
    if (!menu.track) return;
    goToMenu.open = false;
    const placed = placeSubmenuPopover(e.currentTarget, 360, { width: 224, preferLeft: true, respectTopbar: true });
    Object.assign(picker, placed, { open: true, trigger: e.currentTarget, track: menu.track });
  }

  function openGoTo(e) {
    if (!menu.track) return;
    picker.open = false;
    const count =
      (menuIsTrack ? 1 : 0) +
      (menuIsTrack && menu.track?.album_id ? 1 : 0) +
      (menuIsEpisode && menu.track?.album_id ? 1 : 0) +
      menuArtists.length;
    const placed = placeSubmenuPopover(e.currentTarget, Math.max(88, 36 * count + 16), {
      width: 228, preferLeft: true, respectTopbar: true,
    });
    Object.assign(goToMenu, placed, { open: true, trigger: e.currentTarget });
  }

  const menuArtists = $derived.by(() => {
    const track = menu.track;
    if (!track) return [];
    const names = track.artist_names ?? [];
    const ids = track.artist_ids ?? [];
    const linkable = names.map((name, i) => ({ name, id: ids[i] ?? "" })).filter((a) => a.id && a.name);
    if (linkable.length) return linkable;
    return track.artist_id ? [{ name: names[0] ?? "artist", id: track.artist_id }] : [];
  });

  async function addToPlaylist(playlist) {
    if (!picker.track) return;
    const uri = picker.track.uri;
    closeMenus();
    try {
      await api.addPlaylistTracks(playlist.id, [uri]);
      promotePlaylist(playlist.id);
      api.touchPlaylistActivity(playlist.id).catch(() => {});
    } catch (reason) {
      ui.error = `Could not add to ${playlist.name}. ${reason instanceof Error ? reason.message : String(reason ?? "")}`.trim();
    }
  }

  function runMenuAction(fn) {
    const track = menu.track;
    closeMenus();
    if (track) fn(track);
  }

  // Windowed rendering via shared createRowWindow.
  const ROW_H = 48; // must track --row-h
  let bodyEl = $state(null);

  const rowKeys = $derived(trackKeys ?? occurrenceKeys(tracks));
  const rowIdentity = $derived(occurrences(rowKeys));
  const keyMultiplicity = (key) => rowIdentity.multiplicity(key);
  function occurrenceIndex(key, multiplicity) {
    if (multiplicity !== undefined && keyMultiplicity(key) !== multiplicity) return -1;
    return rowIdentity.indexOf(key);
  }

  let focusedKey = $state(null);
  let focusedMultiplicity = $state(0);
  let focusedTrack = null;
  const focusedRow = $derived(focusedKey === null ? -1 : occurrenceIndex(focusedKey, focusedMultiplicity));

  const win = createRowWindow({
    body: () => bodyEl,
    rowHeight: ROW_H,
    overscan: 6,
    length: () => tracks.length,
    enabled: () => !disableWindowing,
    sourceKey: () => `${queueSource}\u0000${playlistId ?? ""}`,
    deps: () => [tracks, playlistId, layoutKey],
    noScrollerShowsAll: true,
    nearbyOnly: () => nearbyWindow,
  });

  const renderedIndices = $derived.by(() => {
    const extra = [];
    if (focusedRow >= 0 && focusedRow < tracks.length) extra.push(focusedRow);
    if (menu.open && tracks[menu.index] === menuRow) extra.push(menu.index);
    return collectIndices(win.first, win.last, tracks.length, extra);
  });
  const visible = $derived(disableWindowing ? tracks : renderedIndices.map((i) => tracks[i]));

  function retainRowFocus(event) {
    const row = event.target.closest(".tl-row");
    if (row) {
      focusedKey = row.dataset.rowKey;
      focusedMultiplicity = keyMultiplicity(focusedKey);
      focusedTrack = tracks[Number(row.dataset.i)];
    }
  }

  let focusOwner = null;
  $effect.pre(() => {
    const owner = focusOwnerKey ?? `${queueSource}\u0000${playlistId ?? ""}\u0000${session.username ?? ""}`;
    if (owner === focusOwner) return;
    focusOwner = owner;
    untrack(() => {
      if (zoneEl?.contains(document.activeElement)) document.activeElement.blur();
      focusedKey = null;
    });
  });
  $effect.pre(() => {
    rowKeys;
    const owner = focusOwner;
    const body = zoneEl;
    const active = untrack(() => document.activeElement);
    if (!body?.contains(active)) return;
    if (untrack(() => focusedKey !== null && (
      focusedRow < 0 || (focusedMultiplicity > 1 && tracks[focusedRow] !== focusedTrack)
    ))) {
      active.blur();
      focusedKey = null;
      return;
    }
    tick().then(() => {
      if (owner === focusOwner && active.isConnected && document.activeElement === document.body) {
        active.focus({ preventScroll: true });
      }
    });
  });
  function releaseRowFocus(event) {
    if (event.relatedTarget && !bodyEl?.contains(event.relatedTarget)) focusedKey = null;
  }

  let headSentinel = $state(null);
  let headStuck = $state(false);
  $effect(() => observeStuck(headSentinel, (stuck) => (headStuck = stuck)));
</script>

{#snippet sortHead(key, label, ariaName, cls = "", iconOnly = false)}
  {#if onSort}
    <button
      class="tl-sort-btn {cls}"
      class:active={sortKey === key}
      aria-label={sortAriaLabel(key, ariaName)}
      aria-pressed={sortKey === key}
      onclick={() => onSort(key)}
    >
      {#if iconOnly}
        <span class="tl-sort-duration-label">{label}</span><Icon name="clock" size={13} />
      {:else}
        {label}
      {/if}
      {#if sortKey === key}
        <span class="tl-sort-indicator" aria-hidden="true">{sortDirection === "asc" ? "↑" : "↓"}</span>
      {/if}
    </button>
  {:else if iconOnly}
    <span class="tl-head-label {cls}" aria-label={label}><Icon name="clock" size={13} /></span>
  {:else}
    <span class="tl-head-label {cls}">{label}</span>
  {/if}
{/snippet}

{#snippet trackRows(items, start, indices = null)}
  {#each items as track, k (rowKeys[indices ? indices[k] : start + k])}
    {@const i = indices ? indices[k] : start + k}
    {@const showMeter = i === currentRow && frame.visible}
    {@const rowTone = showMeter ? coverTone(track.cover_url, track.album_id || track.uri) : null}
    <div
      class="tl-row"
      class:current={i === currentRow}
      class:unavailable={track.unavailable}
      class:skipped={rowSkipped(track)}
      class:drag-source={rowIsSource(i)}
      data-i={i}
      data-row-key={rowKeys[i]}
      style:--mark={rowTone?.mark ?? null}
      style:transform={rowDragTransform(i)}
      style:position={indices ? "absolute" : null}
      style:top={indices ? `${i * ROW_H}px` : null}
      style:left={indices ? "0" : null}
      style:right={indices ? "0" : null}
      role="button"
      aria-disabled={track.unavailable ? "true" : undefined}
      title={track.unavailable ? (track.unavailable_reason || "Unavailable") : undefined}
      tabindex="-1"
      ondblclick={(e) => onRowDblClick(e, i)}
    >
      <span class="c-idx">
        <span class="n">{i + 1}</span>
        {#if showMeter}
          <canvas class="eq" use:vuMeter={rowTone?.mark}></canvas>
        {/if}
        <button
          class="go"
          title={track.unavailable ? (track.unavailable_reason || "Unavailable") : playTitle}
          disabled={track.unavailable}
          onclick={() => onPlayIconClick(i)}
        >
          <Icon name={i === currentRow && playback.playing ? "pause" : "play"} size={12} />
        </button>
      </span>

      {#if colArt}
        <Cover
          src={track.cover_url}
          id={track.album_id || track.uri}
          name={track.album_name || track.name}
          size={36}
          class="c-art"
        />
      {/if}

      <span class="c-title">
        <span class="t-name">{track.name}</span>
        <span class="t-sub">
          {#if showCachedMark && isCached(track)}
            <span class="t-cached" title="Downloaded — this plays from the local cache">
              <Icon name="cached" size={13} />
              <span class="sr-only">Downloaded</span>
            </span>
          {/if}
          {#if rowSkipped(track)}
            <span class="t-skip" title={SKIP_HELP}>
              <Icon name="skipped" size={13} />
              <span class="sr-only">Skipped during playlist playback</span>
            </span>
          {/if}
          <ArtistLinks class="t-artists" {track} />
        </span>
      </span>

      {#if colAlbum}
        <button class="c-album" onclick={() => track.album_id && navigate(track.uri?.startsWith("spotify:episode:") ? "show" : "album", track.album_id)}>
          {track.album_name}
        </button>
      {/if}

      {#if colAdded}
        <span class="c-added">{formatAddedAt(track.added_at)}</span>
      {/if}

      {#if colPlays}
        <span class="c-plays">{formatPlayCount(track.play_count)}</span>
      {/if}

      <span class="c-time">{formatTime(track.duration_ms)}</span>

      {#if rowActions}
        {@render rowActions(track, i)}
      {:else if onRemoveFromQueue}
        <span class="c-more-pair">
          <button class="danger" title="Remove from queue" aria-label="Remove from queue" onclick={() => onRemoveFromQueue(track, i)}>
            <Icon name="x" size={14} />
          </button>
          <button title="More options" aria-label="More options" onclick={(e) => openRowMenu(e, track, i)}>
            <Icon name="more" size={15} />
          </button>
        </span>
      {:else}
        <span class="c-more">
          {#if rowActionLabel && onRowAction}
            <button
              style="width:56px;opacity:1"
              title={rowActionDisabled?.(track, i) ? "Adding…" : rowActionLabel}
              disabled={!!rowActionDisabled?.(track, i)}
              onclick={() => onRowAction(track, i)}
            >{rowActionDisabled?.(track, i) ? "Adding…" : rowActionLabel}</button>
          {:else}
            <button title="More options" onclick={(e) => openRowMenu(e, track, i)}>
              <Icon name="more" size={15} />
            </button>
          {/if}
        </span>
      {/if}
    </div>
  {/each}
{/snippet}

<div
  class="tl {extraClass}"
  class:head-stuck={headStuck}
  class:dense
  class:reordering={engaged}
  style="overflow-anchor: none"
  style:--cols={cols}
>
  {#if showHead}
    <div class="tl-head-sentinel" bind:this={headSentinel} aria-hidden="true"></div>
    <div class="tl-head" class:stuck={headStuck}>
      {@render sortHead("order", "#", "original/custom order")}
      {#if colArt}<span></span>{/if}
      <span class="tl-title-head">
        {@render sortHead("title", "Title", "title")}
        {#if showArtistHead}
          <span class="tl-head-sep" aria-hidden="true"></span>
          {@render sortHead("artist", "Artist", "artist", "tl-artist-sort")}
        {/if}
      </span>
      {#if colAlbum}{@render sortHead("album", "Album", "album")}{/if}
      {#if colAdded}{@render sortHead("added", "Added", "date added")}{/if}
      {#if colPlays}<span class="tl-plays-head">Plays</span>{/if}
      {@render sortHead("duration", "Duration", "duration", "tl-sort-duration", true)}
      <span></span>
    </div>
  {/if}

  <div
    bind:this={bodyEl}
    role="presentation"
    style="overflow-anchor: none; position: relative"
    style:contain={disableWindowing ? undefined : "size layout style"}
    style:height={disableWindowing ? undefined : `${tracks.length * ROW_H}px`}
    onpointerdown={onBodyPointerDown}
    onfocusin={disableWindowing ? undefined : retainRowFocus}
    onfocusout={disableWindowing ? undefined : releaseRowFocus}
  >
    {#if disableWindowing}
      {@render trackRows(visible, 0)}
    {:else}
      <div style="position: absolute; inset: 0 0 auto">
        {@render trackRows(visible, 0, renderedIndices)}
      </div>
    {/if}
    {#if insertion !== null}<div class="tl-insert" style:top="{insertion}px"></div>{/if}
  </div>
</div>

{#if menu.open}
  <Menu class="track-menu" placement={menu} anchor={menu.anchor} group bind:element={menuEl} label="Track actions" onclose={closeMenus}>
    <div class="menu-scroll" use:scrollbar style:max-height="{menu.maxH}px">
      <div class="menu-split" role="group" aria-label="Queue actions">
        <button
          class="menu-item menu-split-primary"
          role="menuitem"
          onclick={() => runMenuAction((t) => api.playNext(t, queueSource).catch(() => {}))}
        >
          <Icon name="play-next" size={16} /><span class="menu-label">Play next</span>
        </button>
        <span class="menu-split-sep" aria-hidden="true"></span>
        <button
          class="menu-item menu-split-secondary"
          role="menuitem"
          title="Add to end of Up Next"
          aria-label="Add to queue"
          onclick={() => runMenuAction((t) => api.addQueue(t, queueSource).catch(() => {}))}
        >
          <Icon name="queue-add" size={15} /><span>Queue</span>
        </button>
      </div>

      {#if menuHasGroup2}
        <div class="menu-sep" role="separator"></div>
        {#if canAddToPlaylist && menuIsTrack}
          <button class="menu-item" aria-haspopup="menu" aria-expanded={picker.open} onclick={openPicker}>
            <Icon name="playlist-add" size={16} /><span class="menu-label">Add to playlist</span>
            <span class="chev"><Icon name="forward" size={14} /></span>
          </button>
        {/if}
        {#if personalConnected() && menuIsTrack}
          <button
            class="menu-item"
            class:liked={menu.liked === true}
            role="menuitemcheckbox"
            aria-checked={menu.liked === true}
            aria-busy={menu.liked === null || menu.likeBusy}
            onclick={toggleLiked}
          >
            <Icon name={menu.liked ? "heart-f" : "heart"} size={16} />
            <span class="menu-label">{menu.liked ? "Remove from Liked Songs" : "Add to Liked Songs"}</span>
          </button>
        {/if}
      {/if}

      {#if menuHasGroup3}
        <div class="menu-sep" role="separator"></div>
        <button class="menu-item" onclick={() => runMenuAction((t) => openTrackEditor(t, playlistId))}>
          <Icon name="scissors" size={16} /><span class="menu-label">Edit playback…</span>
        </button>
        {#if playlistId && menu.editDefined}
          <button
            class="menu-item"
            role="menuitemcheckbox"
            aria-checked={menu.editEnabled}
            disabled={menu.editLoading}
            onclick={toggleEditedVersion}
          >
            <Icon name="waveform" size={16} /><span class="menu-label">Use edited version</span>
            {#if menu.editEnabled}<span class="mark edit-check"><Icon name="check" size={14} /></span>{/if}
          </button>
        {/if}
        {#if menu.editError}
          <p class="menu-error" role="alert">{menu.editError}</p>
        {/if}
        {#if skipsTracked && menu.track?.id}
          <button class="menu-item" disabled={menu.skipPending} title={SKIP_HELP} onclick={toggleRowSkip}>
            <Icon name={rowSkipped(menu.track) ? "restore" : "skipped"} size={16} />
            <span class="menu-label">{rowSkipped(menu.track) ? "Include in playlist" : "Skip in playlist"}</span>
          </button>
        {/if}
        {#if menu.skipError}
          <p class="menu-error" role="alert">{menu.skipError}</p>
        {/if}
        <button class="menu-item" onclick={() => runMenuAction((t) => openCredits(t))}>
          <Icon name="credits" size={16} /><span class="menu-label">View credits</span>
        </button>
      {/if}

      {#if menuHasGroup4}
        <div class="menu-sep" role="separator"></div>
        {#if menuHasGoTo}
          <button class="menu-item" aria-haspopup="menu" aria-expanded={goToMenu.open} onclick={openGoTo}>
            <Icon name="goto" size={16} /><span class="menu-label">Go to</span>
            <span class="chev"><Icon name="forward" size={14} /></span>
          </button>
        {/if}
        {#if menuLink}
          <CopyLinkItem link={menuLink} close={closeMenus} />
        {/if}
      {/if}

      {#if menuIsTrack && playlistId}
        <div class="menu-sep" role="separator"></div>
        <button
          class="menu-item danger"
          onclick={() => runMenuAction((t) => api.removePlaylistTracks(playlistId, [t.uri]).catch(() => {}))}
        >
          <Icon name="trash" size={16} /><span class="menu-label">Remove from this playlist</span>
        </button>
      {:else if onRemoveFromQueue}
        <div class="menu-sep" role="separator"></div>
        <button
          class="menu-item danger"
          onclick={() => { const t = menu.track, idx = menu.index; closeMenus(); if (t) onRemoveFromQueue(t, idx); }}
        >
          <Icon name="x" size={16} /><span class="menu-label">Remove from queue</span>
        </button>
      {/if}
    </div>
  </Menu>
{/if}

{#if picker.open}
  <Menu class="track-submenu submenu" placement={picker} returnTo={picker.trigger} group label="Add to playlist" onclose={() => (picker.open = false)}>
    <div class="menu-scroll" use:scrollbar style:max-height="{picker.maxH}px">
      {#each writablePlaylists() as pl (pl.id)}
        <button class="menu-item" title={pl.name} onclick={() => addToPlaylist(pl)}><span class="menu-label">{pl.name}</span></button>
      {/each}
    </div>
  </Menu>
{/if}

{#if goToMenu.open && menu.track}
  <Menu class="track-submenu submenu" placement={goToMenu} returnTo={goToMenu.trigger} group label="Go to" onclose={() => (goToMenu.open = false)}>
    <div class="menu-scroll" use:scrollbar style:max-height="{goToMenu.maxH}px">
      {#if menuIsTrack}
        <button class="menu-item" onclick={() => runMenuAction((t) => navigate("radio", t.id))}>
          <Icon name="radio" size={16} /><span class="menu-label">Song radio</span>
        </button>
      {/if}
      {#if menuIsEpisode && menu.track?.album_id}
        <button class="menu-item" onclick={() => runMenuAction((t) => navigate("show", t.album_id))}>
          <Icon name="podcast" size={16} /><span class="menu-label">Podcast</span>
        </button>
      {/if}
      {#if menuIsTrack && menu.track?.album_id}
        <button class="menu-item" title={menu.track.album_name || "Album"} onclick={() => runMenuAction((t) => navigate("album", t.album_id))}>
          <Icon name="album" size={16} /><span class="menu-label">Album</span>
        </button>
      {/if}
      {#if menuIsTrack && menuArtists.length}
        <div class="menu-sep" role="separator"></div>
        {#each menuArtists as artist (artist.id)}
          <button class="menu-item" title={artist.name} onclick={() => { closeMenus(); navigateArtist(artist.id, artist.name); }}>
            <Icon name="artist" size={16} /><span class="menu-label">{artist.name}</span>
          </button>
        {/each}
      {/if}
    </div>
  </Menu>
{/if}

<style>
  :global(.menu.track-menu), :global(.menu.track-submenu) { padding: 0; }
  /* Must match MENU_W in script. */
  :global(.menu.track-menu) { width: 264px; min-width: 0; max-width: calc(100vw - 16px); }
  .menu-scroll { padding: var(--s1); overflow-y: auto; overscroll-behavior: contain; }
  .menu-error { max-width: 240px; margin: 4px 10px 7px; color: var(--rose-ink); font-size: var(--t-11); line-height: 1.35; }
  .menu-item .edit-check { color: var(--accent); }
</style>
