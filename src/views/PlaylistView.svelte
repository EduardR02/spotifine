<script module>
  // Single collator shared across all playlist sorts.
  const SORT_COLLATOR = new Intl.Collator(undefined, { numeric: true, sensitivity: "base" });
  const RECOMMENDATION_PAGE_SIZE = 10;

  const SORT_SPECS = {
    title: { value: (t) => String(t?.name ?? "").trim(), numeric: false },
    artist: { value: (t) => (t?.artist_names ?? []).filter(Boolean).join(", ").trim(), numeric: false },
    album: { value: (t) => String(t?.album_name ?? "").trim(), numeric: false },
    added: { value: (t) => Number(t?.added_at), numeric: true },
    duration: { value: (t) => Number(t?.duration_ms), numeric: true },
  };
  const SORT_KEYS = new Set(["order", ...Object.keys(SORT_SPECS)]);
  const SORT_DIRECTIONS = new Set(["asc", "desc"]);

  function compareOptional(left, right, direction, numeric) {
    const lMiss = numeric ? (!Number.isFinite(left) || left <= 0) : !left;
    const rMiss = numeric ? (!Number.isFinite(right) || right <= 0) : !right;
    if (lMiss || rMiss) return lMiss === rMiss ? 0 : (lMiss ? 1 : -1);
    return (numeric ? left - right : SORT_COLLATOR.compare(left, right)) * direction;
  }
</script>

<script>
  import { untrack } from "svelte";
  import { SvelteMap } from "svelte/reactivity";
  import { listen } from "@tauri-apps/api/event";
  import {
    detail,
    library,
    api,
    playback,
    isPlayingSource,
    PlaylistRowQueue,
    navigate,
    route,
    promotePlaylist,
    togglePlay,
    ui,
    session,
    sessionEpoch,
    retryDetail,
    loadPlaylistRecommendations,
    removePlaylistRecommendation,
  } from "../lib/state.svelte.js";
  import TrackList from "../components/TrackList.svelte";
  import TrackFind from "../components/TrackFind.svelte";
  import { findTerms, findTracks } from "../lib/find.js";
  import Cover from "../components/Cover.svelte";
  import Icon from "../components/Icon.svelte";
  import ConfirmDialog from "../components/ConfirmDialog.svelte";
  import PlaylistCleanup from "../components/PlaylistCleanup.svelte";
  import DetailShell from "../components/DetailShell.svelte";
  import SkeletonRows from "../components/SkeletonRows.svelte";
  import { coverTone } from "../lib/covertone.svelte.js";
  import { formatTotal } from "../lib/time.js";
  import { detailArtSize } from "../lib/layout.js";
  import { occurrenceKeys, occurrenceIdentity } from "../lib/occurrence-keys.js";
  import HeaderMenu from "../components/HeaderMenu.svelte";
  import PlaylistActions, { playlistRequest } from "../components/PlaylistActions.svelte";

  const pl = $derived(detail.playlist);
  const artSize = $derived(detailArtSize(ui.paneWidth));
  const tracks = $derived(pl?.tracks ?? []);
  const editable = $derived(!!pl?.owner_id && !!session.username && pl.owner_id === session.username);

  const sortState = $state({ key: "order", direction: "asc" });
  const SORT_STORAGE_PREFIX = "playlist-sort:";

  function readSort(id) {
    if (!id) return { key: "order", direction: "asc" };
    try {
      const saved = JSON.parse(localStorage.getItem(`${SORT_STORAGE_PREFIX}${id}`) ?? "null");
      if (saved && typeof saved === "object"
        && (saved.key === null || SORT_KEYS.has(saved.key))
        && SORT_DIRECTIONS.has(saved.direction)) {
        return { key: saved.key, direction: saved.direction };
      }
    } catch {}
    return { key: "order", direction: "asc" };
  }

  function writeSort(id, key, direction) {
    if (!id || (key !== null && !SORT_KEYS.has(key)) || !SORT_DIRECTIONS.has(direction)) return;
    try { localStorage.setItem(`${SORT_STORAGE_PREFIX}${id}`, JSON.stringify({ key, direction })); } catch {}
  }

  $effect(() => {
    if (route.name !== "playlist" || !route.id) return;
    Object.assign(sortState, readSort(route.id));
  });

  // Known local MOVs carry occurrence tokens with their rows.
  const baseKeys = $derived(
    reorderSession?.rows === tracks ? reorderSession.tokens : occurrenceKeys(tracks),
  );

  // Schwartzian transform: extract each sort key once per row.
  const sorted = $derived.by(() => {
    if (sortState.key === null || (sortState.key === "order" && sortState.direction === "asc")) {
      return { tracks, order: null };
    }
    if (sortState.key === "order") return { tracks: tracks.slice().reverse(), order: "reverse" };
    const spec = SORT_SPECS[sortState.key];
    const dir = sortState.direction === "asc" ? 1 : -1;
    const decorated = tracks
      .map((track, originalIndex) => ({ track, originalIndex, sortValue: spec.value(track) }))
      .sort((a, b) => compareOptional(a.sortValue, b.sortValue, dir, spec.numeric) || a.originalIndex - b.originalIndex);
    return {
      tracks: decorated.map((d) => d.track),
      order: decorated.map((d) => d.originalIndex),
    };
  });
  const sortedTracks = $derived(sorted.tracks);
  const sortedTrackKeys = $derived(
    sorted.order === null ? baseKeys
    : sorted.order === "reverse" ? baseKeys.slice().reverse()
    : sorted.order.map((i) => baseKeys[i]),
  );

  let findQuery = $state("");
  $effect.pre(() => { pl?.id; untrack(() => (findQuery = "")); });
  const found = $derived.by(() => {
    const terms = findTerms(findQuery);
    if (!terms.length) return null;
    const { rows, at } = findTracks(sortedTracks, terms);
    return { rows, at, keys: at.map((i) => sortedTrackKeys[i]) };
  });
  const shownTracks = $derived(found ? found.rows : sortedTracks);
  const shownTrackKeys = $derived(found ? found.keys : sortedTrackKeys);
  const playlistId = $derived(pl?.id);
  const playlistRevision = $derived(pl?.snapshot_id);
  const rowQueue = $derived.by(() => {
    playlistRevision;
    return new PlaylistRowQueue(sortedTracks, `playlist:${playlistId ?? ""}`);
  });
  const playingRow = $derived.by(() => {
    if (!isPlayingSource(rowQueue.context)) return -1;
    let at = playback.current_index;
    if (!rowQueue.installed) {
      at = -1;
      for (let i = 0; i < sortedTracks.length; i++) {
        if (sortedTracks[i].uri !== playback.current_uri) continue;
        if (at !== -1) return -1;
        at = i;
      }
    }
    return found ? found.at.indexOf(at) : at;
  });

  function toggleSort(key) {
    if (!SORT_KEYS.has(key)) return;
    if (sortState.key !== key) { sortState.key = key; sortState.direction = "asc"; }
    else if (sortState.direction === "asc") sortState.direction = "desc";
    else { sortState.key = null; sortState.direction = "asc"; }
    writeSort(route.id, sortState.key, sortState.direction);
  }

  const ownOrderShown = $derived(sortState.key === null || sortState.key === "order");

  // Optimistic serial playlist reorder with rollback reconciliation.
  let reorderSession = null;
  let reorderBlocked = $state(false);
  const move = (list, from, to) => { const [item] = list.splice(from, 1); list.splice(to, 0, item); };
  function showOrder(rows) {
    if (reorderSession) reorderSession.rows = rows;
    detail.playlist = { ...detail.playlist, tracks: rows };
  }
  const activeReorder = (s) =>
    reorderSession === s && route.name === "playlist" && route.id === s.id
    && detail.playlist?.id === s.id && detail.playlist.rows_complete === true;

  async function fetchReorderRefresh(s) {
    const generation = ++s.refreshGeneration;
    let settle;
    const refreshed = new Promise((resolve) => { settle = resolve; });
    const unlisten = await listen("playlist", ({ payload }) => {
      if (!activeReorder(s) || generation !== s.refreshGeneration || payload?.id !== s.id) return;
      if (s.successes && payload.snapshot_id === s.startSnapshot) return;
      settle(payload);
    });
    s.cancelRefresh = () => settle(null);
    let timeout;
    try {
      if (!activeReorder(s)) return null;
      const followed = library.some((entry) => entry.id === s.id);
      const response = await api.browsePlaylist(s.id);
      if (!activeReorder(s)) return null;
      if (!followed) return response;
      return await Promise.race([
        refreshed,
        new Promise((_, reject) => {
          timeout = setTimeout(() => reject(new Error("The playlist refresh did not finish.")), 30000);
        }),
      ]);
    } finally {
      clearTimeout(timeout);
      s.cancelRefresh = null;
      unlisten();
    }
  }

  async function flushReorders(s) {
    if (s.running) return;
    s.running = true;
    try {
      while (activeReorder(s) && s.pending.length) {
        const job = s.pending[0];
        try {
          await api.reorderPlaylistTracks(s.id, job.from, job.to, s.tokens.length);
          if (!activeReorder(s)) return;
          s.pending.shift();
          s.successes++;
          move(s.confirmedTokens, job.from, job.to);
        } catch (error) {
          if (!activeReorder(s)) return;
          reorderBlocked = true;
          ui.error = `Could not reorder playlist: ${String(error?.message ?? error)}`;
          let fresh;
          try { fresh = await fetchReorderRefresh(s); }
          catch (refreshError) {
            if (activeReorder(s)) {
              ui.error = `Could not refresh playlist after reorder failed: ${String(refreshError?.message ?? refreshError)}`;
              s.pending.length = 0;
            }
            return;
          }
          if (!activeReorder(s)) return;
          s.pending.shift();
          if (!fresh || fresh.id !== s.id || !Array.isArray(fresh.tracks)) {
            ui.error = "Could not refresh playlist after reorder failed.";
            s.pending.length = 0;
            return;
          }
          if (fresh.rows_complete !== true) {
            s.pending.length = 0;
            reorderSession = null;
            detail.playlist = fresh;
            reorderBlocked = false;
            return;
          }
          const list = fresh.tracks.slice();
          const freshTokens = occurrenceKeys(list);
          s.tokens = freshTokens.length === s.confirmedTokens.length
            && freshTokens.every((t, i) => occurrenceIdentity(t) === occurrenceIdentity(s.confirmedTokens[i]))
            ? s.confirmedTokens.slice() : freshTokens;
          s.confirmedTokens = s.tokens.slice();
          for (const pending of s.pending.splice(0)) {
            const from = s.tokens.indexOf(pending.token);
            const neighbor = s.tokens.indexOf(pending.neighbor);
            if (from < 0 || neighbor < 0) {
              ui.error = "Playlist changed while reordering; a pending move could not be applied.";
              continue;
            }
            const to = pending.after ? (neighbor < from ? neighbor + 1 : neighbor) : (neighbor < from ? neighbor : neighbor - 1);
            if (from === to) continue;
            move(s.tokens, from, to);
            move(list, from, to);
            s.pending.push({ ...pending, from, to });
          }
          s.rows = list;
          detail.playlist = { ...fresh, tracks: list };
          reorderBlocked = false;
        }
      }
    } finally {
      s.running = false;
    }
  }

  function reorderTracks(from, to) {
    if (reorderBlocked || !editable || !ownOrderShown || pl?.rows_complete !== true) return;
    const list = detail.playlist?.tracks, id = pl?.id;
    if (!id || route.name !== "playlist" || route.id !== id || !Array.isArray(list)
      || from === to || from < 0 || to < 0 || from >= list.length || to >= list.length) return;
    const mirrored = sortState.key === "order" && sortState.direction === "desc";
    const last = list.length - 1;
    const actualFrom = mirrored ? last - from : from;
    const actualTo = mirrored ? last - to : to;
    if (!reorderSession || reorderSession.id !== id || (!reorderSession.pending.length && reorderSession.rows !== list)) {
      const tokens = occurrenceKeys(list);
      reorderSession = {
        id, tokens, confirmedTokens: tokens.slice(), pending: [], running: false,
        startSnapshot: pl.snapshot_id, successes: 0, refreshGeneration: 0, cancelRefresh: null,
      };
    }
    const s = reorderSession;
    const rows = list.slice();
    move(rows, actualFrom, actualTo);
    move(s.tokens, actualFrom, actualTo);
    showOrder(rows);
    s.pending.push({
      from: actualFrom, to: actualTo, token: s.tokens[actualTo],
      after: actualTo > actualFrom,
      neighbor: s.tokens[actualTo > actualFrom ? actualTo - 1 : actualTo + 1],
    });
    flushReorders(s);
  }

  $effect(() => {
    const list = pl?.tracks;
    const rowsComplete = pl?.rows_complete === true;
    if (!list) return;
    untrack(() => {
      const s = reorderSession;
      if (s && !rowsComplete) {
        s.pending.length = 0; s.cancelRefresh?.(); reorderSession = null; reorderBlocked = false;
        return;
      }
      if (!s?.pending.length || !activeReorder(s) || s.rows === list) return;
      const incoming = occurrenceKeys(list);
      if (incoming.length !== s.tokens.length || incoming.every((t, i) => t === s.tokens[i])) return;
      const rows = new Map(incoming.map((t, i) => [t, list[i]]));
      if (s.tokens.some((t) => !rows.has(t))) return;
      showOrder(s.tokens.map((t) => rows.get(t)));
    });
  });

  const artPool = $derived.by(() => {
    if (pl?.cover_url) return [];
    const covers = [], seen = new Set();
    for (const track of tracks) {
      if (!track?.cover_url || seen.has(track.cover_url)) continue;
      seen.add(track.cover_url);
      covers.push(track.cover_url);
      if (covers.length === 4) break;
    }
    return covers;
  });
  const tone = $derived(coverTone(pl?.cover_url || (pl?.cover_urls?.length ? pl.cover_urls : artPool), pl?.id ?? ""));

  // Grouped rename, delete, and cleanup interaction states.
  const rename = $state({ open: false, id: null, draft: "", saving: false, error: "" });
  const del = $state({ open: false, id: null, busy: false, error: "" });
  let renameInput = $state(null);
  let headerActions = $state(null);
  let cleanupId = $state(null);
  let activeId = null;
  let identity = 0;

  const isTarget = (id, started = identity) => started === identity && route.name === "playlist" && route.id === id;

  $effect.pre(() => {
    const id = route.name === "playlist" ? route.id : null;
    if (id === activeId) return;
    activeId = id;
    identity++;
    reorderSession?.cancelRefresh?.();
    reorderSession = null;
    reorderBlocked = false;
    Object.assign(rename, { open: false, id: null, draft: "", saving: false, error: "" });
    Object.assign(del, { open: false, id: null, busy: false, error: "" });
    cleanupId = null;
  });
  $effect(() => () => reorderSession?.cancelRefresh?.());
  $effect(() => {
    if (cleanupId && (!isTarget(cleanupId) || pl?.id !== cleanupId || !editable)) cleanupId = null;
  });
  $effect(() => {
    if (rename.open && editable) queueMicrotask(() => { renameInput?.focus(); renameInput?.select(); });
  });

  $effect(() => {
    const request = playlistRequest.action;
    if (!request || !pl || pl.id !== playlistRequest.id || route.id !== pl.id) return;
    untrack(() => {
      playlistRequest.id = playlistRequest.action = null;
      if (request === "rename") startRename();
      else if (request === "cleanup" && editable && tracks.length) cleanupId = pl.id;
      else if (request === "delete") requestDelete();
    });
  });

  // Lazy session-cached recommendations footer.
  let recommendations = $state([]);
  let recommendationPage = $state(0);
  const recommendationPageCount = $derived(Math.ceil(recommendations.length / RECOMMENDATION_PAGE_SIZE));
  const visibleRecommendations = $derived(
    recommendations.slice(recommendationPage * RECOMMENDATION_PAGE_SIZE, (recommendationPage + 1) * RECOMMENDATION_PAGE_SIZE),
  );
  const recommendationAdds = $state({});
  const rec = $state({ id: null, revision: "", status: "idle" }); // idle | loading | ready | failed | empty
  let recommendationFooter = $state(null);

  $effect(() => {
    const id = pl?.id ?? null, revision = pl?.snapshot_id ?? "";
    if (rec.id === id && rec.revision === revision) return;
    if (rec.id !== id) recommendationPage = 0;
    Object.assign(rec, { id, revision, status: "idle" });
    recommendations = [];
  });

  $effect(() => {
    const node = recommendationFooter, id = pl?.id, revision = pl?.snapshot_id ?? "";
    if (!node || !id || rec.status !== "idle") return;
    const root = node.closest(".scroll");
    if (!root) return;
    const observer = new IntersectionObserver(
      ([entry]) => { if (entry.isIntersecting) requestRecommendations(id, revision); },
      { root, rootMargin: "0px 0px 480px 0px" },
    );
    observer.observe(node);
    return () => observer.disconnect();
  });

  async function requestRecommendations(expectedId = pl?.id, expectedRevision = pl?.snapshot_id ?? "") {
    const revision = expectedRevision ?? "";
    if (!expectedId || rec.id !== expectedId || rec.revision !== revision
      || rec.status === "loading" || rec.status === "ready" || rec.status === "empty") return;
    rec.status = "loading";
    try {
      const list = await loadPlaylistRecommendations(expectedId, revision);
      if (rec.id !== expectedId || rec.revision !== revision || !isTarget(expectedId)) return;
      setRecommendations(list);
    } catch {
      if (rec.id === expectedId && rec.revision === revision) rec.status = "failed";
    }
  }

  function setRecommendations(list) {
    recommendations = list;
    recommendationPage = Math.min(recommendationPage, Math.max(0, Math.ceil(list.length / RECOMMENDATION_PAGE_SIZE) - 1));
    rec.status = list.length ? "ready" : "empty";
  }

  function moveRecommendations(by) {
    const next = recommendationPage + by;
    if (next >= 0 && next < recommendationPageCount) recommendationPage = next;
  }

  function playRecommendation(index) {
    if (visibleRecommendations[index]) api.playQueue(visibleRecommendations, index, `playlist:${pl?.id ?? ""}`).catch(() => {});
  }

  const recommendationAddKey = (id, uri) => `${id}\u0000${uri}`;
  function recommendationAddDisabled(track) {
    const uri = String(track?.uri ?? "").trim();
    return !!rec.id && !!uri && !!recommendationAdds[recommendationAddKey(rec.id, uri)];
  }

  async function addRecommendation(track) {
    const id = pl?.id, revision = pl?.snapshot_id ?? "", uri = String(track?.uri ?? "").trim();
    if (!id || !editable || !uri) return;
    const key = recommendationAddKey(id, uri);
    if (recommendationAdds[key]) return;
    recommendationAdds[key] = true;
    try {
      await api.addPlaylistTracks(id, [uri]);
      removePlaylistRecommendation(id, revision, uri);
      promotePlaylist(id);
      api.touchPlaylistActivity(id).catch(() => {});
      if (rec.id === id && rec.revision === revision) {
        setRecommendations(recommendations.filter((c) => c.uri !== uri));
      }
    } catch {}
    finally { delete recommendationAdds[key]; }
  }

  function playQueue(_queue, index, options = undefined) {
    const sourceId = pl?.id, epoch = sessionEpoch();
    return rowQueue.play(index, options).then((played) => {
      if (played === false || !sourceId || epoch !== sessionEpoch()) return;
      promotePlaylist(sourceId, { played: true });
      api.touchPlaylist(sourceId).catch(() => {});
    });
  }

  function playFrom(i) {
    if (!pl) return;
    const at = found ? found.at[i] : i;
    if (sortedTracks[at]) playQueue(sortedTracks, at).catch(() => {});
  }

  const playingThis = $derived(isPlayingSource(`playlist:${pl?.id ?? ""}`));

  // Live skip overlay preserving optimistic order against authoritative snapshots.
  const excludedSnapshot = $derived(pl?.excluded_track_ids ?? null);
  const pendingSkips = new SvelteMap();
  let skipOwner = null;
  $effect.pre(() => {
    const id = pl?.id, epoch = sessionEpoch();
    if (skipOwner?.id === id && skipOwner?.epoch === epoch) return;
    skipOwner = { id, epoch };
    pendingSkips.clear();
  });
  const excludedTrackIds = $derived.by(() => {
    if (!excludedSnapshot) return null;
    const live = new Set(excludedSnapshot.map(String));
    for (const [id, intent] of pendingSkips) {
      if (intent.acknowledged && excludedSnapshot !== intent.snapshot) continue;
      if (intent.exclude) live.add(id);
      else live.delete(id);
    }
    return [...live];
  });
  $effect(() => {
    for (const [id, intent] of pendingSkips) {
      if (intent.acknowledged && excludedSnapshot !== intent.snapshot) pendingSkips.delete(id);
    }
  });
  function setTrackExcluded(id, exclude) {
    const owner = skipOwner;
    if (!owner?.id || owner.id !== pl?.id || owner.epoch !== sessionEpoch()) return Promise.resolve();
    const previous = pendingSkips.get(id)?.promise;
    const intent = { exclude, acknowledged: false, snapshot: null, promise: null };
    const currentOwner = () => skipOwner === owner && owner.id === pl?.id && owner.epoch === sessionEpoch();
    pendingSkips.set(id, intent);
    intent.promise = (async () => {
      if (previous) await previous.catch(() => {});
      if (owner.epoch !== sessionEpoch()) return;
      try {
        await api.setPlaylistTrackExcluded(owner.id, id, exclude);
        if (!currentOwner() || pendingSkips.get(id) !== intent) return;
        const snap = excludedSnapshot;
        if ((snap ?? []).map(String).includes(id) === exclude) pendingSkips.delete(id);
        else pendingSkips.set(id, { ...intent, acknowledged: true, snapshot: snap });
      } catch (reason) {
        if (currentOwner() && pendingSkips.get(id) === intent) pendingSkips.delete(id);
        throw reason;
      }
    })();
    return intent.promise;
  }

  const skippedSet = $derived(new Set((excludedTrackIds ?? []).map(String)));
  const automaticStartIndex = $derived(sortedTracks.findIndex((t) => !t.unavailable && !skippedSet.has(String(t.id))));
  const automaticStartBlocked = $derived(
    pl && tracks.length > 0 && automaticStartIndex < 0 ? "Every song in this playlist is skipped or unavailable." : "",
  );

  function playOrToggle() {
    if (playingThis) togglePlay();
    else if (sortedTracks.length && automaticStartIndex >= 0) playQueue(sortedTracks, automaticStartIndex, { automaticStart: true }).catch(() => {});
  }

  async function shufflePlay() {
    if (!sortedTracks.length || automaticStartIndex < 0) return;
    try {
      await api.setShuffle(true);
      await playQueue(sortedTracks, automaticStartIndex, { automaticStart: true });
    } catch {}
  }

  function startRename() {
    if (!editable || pl?.id !== route.id) return;
    Object.assign(rename, { open: true, id: pl.id, draft: pl.name ?? "", error: "" });
  }

  function cancelRename() {
    if (!rename.saving) Object.assign(rename, { open: false, id: null, draft: "", error: "" });
  }

  async function commitRename() {
    const id = rename.id, started = identity, n = rename.draft.trim();
    if (!rename.open || !id || pl?.id !== id || route.id !== id || !editable || rename.saving) return;
    if (!n) { rename.error = "Playlist name cannot be empty."; return; }
    if (n === pl.name) { cancelRename(); return; }
    rename.saving = true;
    rename.error = "";
    try {
      await api.renamePlaylist(id, n);
      if (isTarget(id, started) && rename.id === id) Object.assign(rename, { open: false, id: null });
    } catch (error) {
      if (isTarget(id, started) && rename.id === id) {
        rename.error = error instanceof Error ? error.message : String(error || "Could not rename this playlist.");
      }
    } finally {
      if (isTarget(id, started) && rename.id === id) rename.saving = false;
    }
  }

  function requestDelete() {
    cleanupId = null;
    if (!editable || pl?.id !== route.id) return;
    Object.assign(del, { open: true, id: pl.id, error: "" });
  }

  async function deletePlaylist() {
    const id = del.id, started = identity;
    if (!del.open || !id || pl?.id !== id || route.id !== id || !editable || del.busy) return;
    del.busy = true;
    del.error = "";
    try {
      await api.deletePlaylist(id);
      if (isTarget(id, started) && del.id === id) {
        Object.assign(del, { open: false, id: null });
        navigate("library");
      }
    } catch (error) {
      if (isTarget(id, started) && del.id === id) {
        del.error = error instanceof Error ? error.message : String(error || "Could not delete this playlist.");
      }
    } finally {
      if (isTarget(id, started) && del.id === id) del.busy = false;
    }
  }
</script>

<DetailShell
  {tone}
  ready={!!pl}
  error={detail.error}
  tag="Playlist"
  {artSize}
  errorHeading="This playlist could not be loaded."
  onRetry={retryDetail}
  showLibraryBack
  loadingActions
>
  {#snippet loadingBody()}
    <SkeletonRows count={9} style="margin-top:var(--s6)" />
  {/snippet}

  <header class="detail-head">
    <Cover src={pl.cover_url} srcs={pl.cover_urls?.length ? pl.cover_urls : artPool} id={pl.id} name={pl.name} size={artSize} lg raised />
    <div>
      <span class="tag">Playlist</span>
      {#if rename.open && rename.id === pl.id && route.id === rename.id && editable}
        <form class="rename-form" aria-label="Rename playlist" onsubmit={(e) => { e.preventDefault(); commitRename(); }}>
          <span class="field lg">
            <input
              bind:this={renameInput}
              bind:value={rename.draft}
              aria-label="Playlist name"
              aria-invalid={!!rename.error}
              disabled={rename.saving}
              onkeydown={(e) => { if (e.key === "Escape") { e.preventDefault(); e.stopPropagation(); cancelRename(); } }}
              spellcheck="false"
            />
          </span>
          <div class="rename-controls">
            <button class="pill accent" type="submit" disabled={rename.saving}>{rename.saving ? "Saving…" : "Save"}</button>
            <button class="pill" type="button" disabled={rename.saving} onclick={cancelRename}>Cancel</button>
          </div>
          {#if rename.error}<p class="inline-error" role="alert">{rename.error}</p>{/if}
        </form>
      {:else}
        <h1 class="detail-title">{pl.name}</h1>
      {/if}
      <p class="detail-meta">
        <button class="who" title="Open {pl.owner}'s profile" onclick={() => navigate("profile", pl.owner_id || pl.owner)}>{pl.owner}</button>
        <span class="sep">/</span><span class="num">{tracks.length} songs</span>
        {#if tracks.length}<span class="sep">/</span><span class="num">{formatTotal(tracks)}</span>{/if}
      </p>
      <div class="actions" bind:this={headerActions}>
        <button class="play-lg" title={playingThis ? (playback.playing ? "Pause" : "Resume") : "Play"} onclick={playOrToggle} disabled={!tracks.length}>
          <Icon name={playingThis && playback.playing ? "pause" : "play"} size={22} />
        </button>
        <button class="btn-round lg" title="Shuffle" aria-label="Shuffle" onclick={shufflePlay} disabled={!tracks.length}>
          <Icon name="shuffle" size={20} />
        </button>
        <HeaderMenu label="Playlist actions">
          {#snippet children(close)}
            <PlaylistActions playlist={pl} trackCount={tracks.length} {close} onRename={startRename} onCleanup={() => (cleanupId = pl.id)} onDelete={requestDelete} />
          {/snippet}
        </HeaderMenu>
        {#if tracks.length || findQuery}
          {#key pl.id}
            <TrackFind bind:query={findQuery} status={found ? `${found.rows.length} of ${tracks.length}` : ""} />
          {/key}
        {/if}
      </div>
      {#if automaticStartBlocked}<p class="start-blocked" role="alert">{automaticStartBlocked}</p>{/if}
      {#if editable && tracks.length && pl.rows_complete !== true}
        <p class="start-blocked">Reordering is unavailable until every playlist item can be shown, including local files and songs that could not be loaded.</p>
      {/if}
    </div>
  </header>

  {#if found && !found.rows.length}
    <div class="empty">
      <p class="h">No songs match “{findQuery.trim()}”.</p>
      <p class="sub">Find looks at song names and artists in this playlist.</p>
    </div>
  {:else if tracks.length}
    <div style="margin-top:var(--s6)">
      <TrackList
        tracks={shownTracks}
        trackKeys={shownTrackKeys}
        projectedCurrent={playingRow}
        {playFrom}
        playlistId={editable ? pl.id : null}
        queueContext={`playlist:${pl?.id ?? ""}`}
        showAdded
        sortKey={sortState.key}
        sortDirection={sortState.direction}
        onSort={toggleSort}
        {excludedTrackIds}
        onSetExcluded={setTrackExcluded}
        onReorder={editable && ownOrderShown && !found && pl.rows_complete === true && !reorderBlocked ? reorderTracks : null}
      />
    </div>
  {:else}
    <div class="empty">
      <p>No songs here yet.</p>
      <p class="sub">Find something in Search and add it to this playlist.</p>
    </div>
  {/if}

  <div bind:this={recommendationFooter} aria-hidden={rec.status === "empty" ? "true" : undefined}>
    {#if rec.status !== "empty"}
      <section class="section" aria-labelledby="playlist-recommendations-title">
        <div class="section-head">
          <h2 class="section-title" id="playlist-recommendations-title">Recommended</h2>
          {#if recommendationPageCount > 1}
            <div class="recommendation-pages" role="group" aria-label="Recommendation pages">
              <button class="btn-round" aria-label="Previous recommendations" title="Previous recommendations" aria-disabled={recommendationPage === 0} onclick={() => moveRecommendations(-1)}>
                <Icon name="back" size={15} />
              </button>
              <span class="section-count" role="status">{recommendationPage + 1} / {recommendationPageCount}</span>
              <button class="btn-round" aria-label="Next recommendations" title="Next recommendations" aria-disabled={recommendationPage + 1 === recommendationPageCount} onclick={() => moveRecommendations(1)}>
                <Icon name="fwd" size={15} />
              </button>
            </div>
          {:else if rec.status === "idle" || rec.status === "failed"}
            <button class="link-more" onclick={() => requestRecommendations(pl.id, pl.snapshot_id)}>
              {rec.status === "failed" ? "Retry recommendations" : "Load recommendations"}
            </button>
          {/if}
        </div>
        {#if rec.status === "loading" && !recommendations.length}
          <SkeletonRows count={4} />
        {:else if recommendations.length}
          <TrackList
            tracks={visibleRecommendations}
            playFrom={playRecommendation}
            showHead={false}
            queueContext={`playlist:${pl?.id ?? ""}`}
            allowAddToPlaylist={false}
            disableWindowing
            rowActionLabel={editable ? "Add" : null}
            rowActionDisabled={editable ? recommendationAddDisabled : null}
            onRowAction={editable ? addRecommendation : null}
          />
        {/if}
      </section>
    {/if}
  </div>
</DetailShell>

{#if del.open && del.id === pl?.id && isTarget(del.id) && editable}
  <ConfirmDialog
    open={del.open}
    title="Delete this playlist?"
    message={`"${pl?.name ?? "This playlist"}" and its ${tracks.length} songs are removed from your library.`}
    confirmLabel="Delete playlist"
    busyLabel="Deleting…"
    busy={del.busy}
    error={del.error}
    onConfirm={deletePlaylist}
    onCancel={() => Object.assign(del, { open: false, id: null, error: "" })}
  />
{/if}
{#if cleanupId && cleanupId === pl?.id && isTarget(cleanupId) && editable}
  {#key cleanupId}
    <PlaylistCleanup
      playlist={pl}
      onClose={() => { cleanupId = null; queueMicrotask(() => headerActions?.querySelector('[aria-haspopup="menu"]')?.focus()); }}
    />
  {/key}
{/if}

<style>
  .recommendation-pages { display: flex; align-items: center; gap: var(--s1); }
  .recommendation-pages .section-count { color: var(--fg); }
  .recommendation-pages button[aria-disabled="true"] { color: var(--fg-3); opacity: 0.45; background: transparent; cursor: default; }
</style>
