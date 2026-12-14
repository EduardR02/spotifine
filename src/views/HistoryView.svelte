<script>
  import { untrack } from "svelte";
  import {
    api,
    library,
    navigate,
    navigateArtist,
    openCredits,
    presentation,
    promotePlaylist,
    session,
    sessionEpoch,
    ui,
    writablePlaylists,
  } from "../lib/state.svelte.js";
  import Cover from "../components/Cover.svelte";
  import Icon from "../components/Icon.svelte";
  import Menu, { focusFirstMenuItem, placeAnchoredPopover, placePointPopover, placeSubmenuPopover } from "../components/Menu.svelte";
  import { createSubmenuHover } from "../lib/submenu-hover.js";
  import CopyLinkItem from "../components/CopyLinkItem.svelte";
  import Select from "../components/Select.svelte";
  import SearchField from "../components/SearchField.svelte";
  import ConfirmDialog from "../components/ConfirmDialog.svelte";
  import { personalConnected, setLiked } from "../lib/personal.svelte.js";
  import { spotifyLink } from "../lib/spotify-link.js";
  import { scrollbar } from "../lib/scrollbar.js";
  import { formatTime } from "../lib/time.js";
  import { observeStuck } from "../lib/sticky.js";
  import { createRowWindow, collectIndices } from "../lib/virtual.svelte.js";
  import { localDayRelation } from "../lib/history-date.js";

  const ROW_H = 48; // must track --row-h
  const PAGE = 100;
  const FILTER_DEBOUNCE_MS = 180;
  const MAX_CACHED_PAGES = 20;
  const SORTS = [
    { value: "recent", label: "Newest first" },
    { value: "oldest", label: "Oldest first" },
    { value: "title", label: "Song title" },
    { value: "artist", label: "Artist" },
  ];

  const pages = new Map();
  let pagesVersion = $state(0), total = $state(0), recorded = $state(0);
  let loaded = $state(false), error = $state("");
  const inflight = new Set();
  let generation = 0, committedQuery = "", committedSort = $state("recent");
  $effect(() => () => { generation += 1; inflight.clear(); });

  let query = $state(""), sort = $state("recent");
  let confirmClear = $state(false), clearing = $state(false), clearError = $state("");
  let bodyEl = $state(null), blockEl = $state(null), blockSentinel = $state(null);
  let blockStuck = $state(false), topRow = $state(0), focusedKey = $state(null);
  let debounceTimer = 0;

  $effect(() => observeStuck(blockSentinel, (stuck) => (blockStuck = stuck)));

  function touchPage(pageIndex) {
    const entries = pages.get(pageIndex);
    if (!entries) return;
    pages.delete(pageIndex);
    pages.set(pageIndex, entries);
  }

  function evictOldPages() {
    if (pages.size <= MAX_CACHED_PAGES) return;
    const keep = new Set();
    for (let p = Math.floor(Math.max(0, win.curFirst - 1) / PAGE); p <= Math.floor(Math.max(0, win.curLast) / PAGE); p++) keep.add(p);
    keep.add(Math.floor(Math.max(0, topRow) / PAGE));
    const focused = untrack(() => focusedRow);
    if (focused >= 0) keep.add(Math.floor(focused / PAGE));
    for (const pageIndex of pages.keys()) {
      if (pages.size <= MAX_CACHED_PAGES) break;
      if (!keep.has(pageIndex)) pages.delete(pageIndex);
    }
  }

  const win = createRowWindow({
    body: () => bodyEl,
    rowHeight: ROW_H,
    overscan: 6,
    length: () => (loaded ? total : 0),
    deps: () => [total, loaded],
    onMeasure(_scroller, _first, _last, changed) {
      const length = loaded ? total : 0;
      const above = (blockEl?.getBoundingClientRect().bottom ?? 0) - bodyEl.getBoundingClientRect().top;
      topRow = Math.min(Math.max(0, Math.ceil(above / ROW_H)), Math.max(0, length - 1));
      if (changed) loadWindow();
    },
  });

  const focusedRow = $derived.by(() => {
    pagesVersion;
    if (focusedKey === null) return -1;
    for (const [page, entries] of pages) {
      const offset = entries.findIndex((entry) => entry.key === focusedKey);
      if (offset >= 0) return page * PAGE + offset;
    }
    return -1;
  });

  const renderedIndices = $derived(
    collectIndices(win.first, win.last, loaded ? total : 0, focusedRow >= 0 ? [focusedRow] : []),
  );

  function retainRowFocus(event) {
    const row = event.target.closest("[data-history-key]");
    if (row) focusedKey = row.dataset.historyKey;
  }
  function releaseRowFocus(event) {
    if (!bodyEl?.contains(event.relatedTarget)) focusedKey = null;
  }

  const dayFormatter = new Intl.DateTimeFormat(undefined, { weekday: "short", day: "numeric", month: "short" });
  const yearDayFormatter = new Intl.DateTimeFormat(undefined, { day: "numeric", month: "short", year: "numeric" });
  const timeFormatter = new Intl.DateTimeFormat(undefined, { hour: "2-digit", minute: "2-digit" });
  const countFormatter = new Intl.NumberFormat();

  function prepareEntry(entry, index, now, nowYear) {
    const date = new Date(entry.started_at);
    const dayStart = new Date(date.getFullYear(), date.getMonth(), date.getDate()).getTime();
    const rel = localDayRelation(entry.started_at, now);
    const dayLabel = rel || (date.getFullYear() === nowYear ? dayFormatter.format(date) : yearDayFormatter.format(date));
    const dur = entry.track.duration_ms || 0;
    const heardPct = entry.completed
      ? 100
      : (dur > 0 ? Math.min(100, Math.max(2, Math.round((entry.ms_played / dur) * 100))) : 0);
    const heardTime = formatTime(entry.ms_played);
    const heardTitle = entry.completed
      ? `Played in full — ${formatTime(entry.track.duration_ms)}`
      : `Skipped — ${heardTime} of ${formatTime(entry.track.duration_ms)} heard`;
    return {
      ...entry,
      key: JSON.stringify([entry.started_at, entry.track_id ?? entry.track.uri, entry.context, index]),
      dayStart,
      iso: date.toISOString(),
      dayLabel,
      clock: timeFormatter.format(date),
      artists: (entry.track.artist_names ?? []).join(", "),
      heardPct,
      heardTitle,
      heardTime,
    };
  }

  const KINDS = { playlist: "Playlist", album: "Album", artist: "Artist", radio: "Radio", show: "Podcast" };
  const playlistById = $derived(new Map(library.map((entry) => [entry.id, entry])));

  function sourceLabel(context) {
    if (!context) return "";
    if (context === "liked") return "Liked Songs";
    if (context === "search") return "Search";
    if (context === "history") return "History";
    const sep = context.indexOf(":");
    const kind = sep === -1 ? context : context.slice(0, sep);
    const id = sep === -1 ? "" : context.slice(sep + 1);
    if (kind === "playlist" && id) {
      const playlist = playlistById.get(id);
      if (playlist?.name) return playlist.name;
    }
    return KINDS[kind] || "Queue";
  }

  function sourceRoute(context) {
    if (!context) return null;
    if (context === "liked") return { name: "liked", id: null };
    const sep = context.indexOf(":");
    if (sep <= 0) return null;
    const kind = context.slice(0, sep);
    const id = context.slice(sep + 1).trim();
    if (!id) return null;
    if (kind === "playlist" || kind === "album" || kind === "artist" || kind === "radio" || kind === "show") {
      return { name: kind, id };
    }
    return null;
  }

  function openSource(e, entry) {
    e.stopPropagation();
    const target = sourceRoute(entry.context);
    if (!target) return;
    if (target.name === "artist") {
      const idx = (entry.track?.artist_ids ?? []).indexOf(target.id);
      const hint = idx >= 0 ? (entry.track?.artist_names?.[idx] ?? "") : (entry.track?.artist_names?.[0] ?? "");
      navigateArtist(target.id, hint);
    } else {
      navigate(target.name, target.id);
    }
  }

  function entryAt(index) {
    pagesVersion;
    if (index < 0 || index >= total) return null;
    return pages.get(Math.floor(index / PAGE))?.[index % PAGE] ?? null;
  }

  const grouped = $derived(committedSort === "recent" || committedSort === "oldest");
  const filtering = $derived(query.trim().length > 0);
  const hasList = $derived(!error && (!loaded || total > 0));

  const pane = $derived(ui.paneWidth || 1200);
  const colSource = $derived(pane >= 660);
  const colPlayed = $derived(pane >= 500);
  const clearLabelled = $derived(pane >= 770);
  const showSummary = $derived(pane >= 700);
  const dense = $derived(pane < 760);
  const cols = $derived(["88px", "36px", "minmax(0, 1fr)", colSource && "minmax(0, 0.58fr)", colPlayed && "108px", "28px"].filter(Boolean).join(" "));

  const visible = $derived.by(() =>
    renderedIndices.map((index) => {
      const entry = entryAt(index);
      const previous = entryAt(index - 1);
      const opensDay = grouped && !!entry && (index === 0 || (!!previous && previous.dayStart !== entry.dayStart));
      return {
        index, entry, opensDay, headsList: index === 0,
        repeat: grouped && !opensDay && !!entry && !!previous && previous.track.uri === entry.track.uri,
      };
    }),
  );

  const headDay = $derived.by(() => {
    if (!grouped || !total) return "";
    const entry = entryAt(Math.min(topRow, total - 1));
    return entry ? entry.dayLabel : "";
  });

  async function fetchPage(index, mine) {
    if (inflight.has(index) || pages.has(index)) return;
    inflight.add(index);
    try {
      const page = await api.getHistory(index * PAGE, PAGE, committedQuery, committedSort);
      if (mine !== generation) return;
      const changed = loaded && page.recorded !== recorded;
      if (changed) { generation += 1; focusedKey = null; inflight.clear(); pages.clear(); }
      total = page.total;
      recorded = page.recorded;
      const base = index * PAGE;
      const now = Date.now();
      const nowYear = new Date(now).getFullYear();
      const prepared = page.entries.map((entry, off) => prepareEntry(entry, base + off, now, nowYear));
      pages.delete(index);
      pages.set(index, prepared);
      evictOldPages();
      pagesVersion += 1;
      loaded = true;
      error = "";
      if (changed) loadWindow();
    } catch (reason) {
      if (mine !== generation) return;
      error = String(reason || "Could not load listening history.");
      loaded = true;
    } finally {
      if (mine === generation) inflight.delete(index);
    }
  }

  function loadWindow() {
    const mine = generation;
    const from = Math.max(0, win.curFirst - 1);
    const to = loaded ? Math.min(win.curLast, total) : 1;
    const first = Math.floor(from / PAGE);
    const last = Math.max(first, Math.floor(Math.max(from, to - 1) / PAGE));
    for (let index = first; index <= last; index += 1) {
      if (pages.has(index)) touchPage(index);
      else fetchPage(index, mine);
    }
  }

  function reload() {
    generation += 1;
    focusedKey = null;
    inflight.clear();
    committedQuery = query.trim();
    committedSort = sort;
    pages.clear();
    pagesVersion += 1;
    total = 0;
    loaded = false;
    error = "";
    topRow = 0;
    win.reset(true);
    loadWindow();
  }

  let started = false, lastSort = "recent";
  $effect(() => {
    void query;
    const order = sort;
    if (!started) {
      started = true;
      committedQuery = query.trim();
      committedSort = order;
      untrack(loadWindow);
      return;
    }
    const orderChanged = order !== lastSort;
    lastSort = order;
    if (debounceTimer) clearTimeout(debounceTimer);
    debounceTimer = setTimeout(() => { debounceTimer = 0; untrack(reload); }, orderChanged ? 0 : FILTER_DEBOUNCE_MS);
    return () => { if (debounceTimer) clearTimeout(debounceTimer); debounceTimer = 0; };
  });

  async function clearAll() {
    if (clearing) return;
    clearing = true;
    clearError = "";
    try {
      await api.clearHistory();
      query = "";
      recorded = 0;
      confirmClear = false;
      reload();
    } catch (reason) {
      clearError = String(reason || "Could not clear listening history.");
    } finally {
      clearing = false;
    }
  }

  const replay = (entry) => api.playQueue([entry.track], 0, "history").catch(() => {});

  // Shared context menu state for history rows.
  const MENU_MAX_H = 296;
  const MENU_W = 264;
  const menu = $state({
    open: false, x: 0, top: null, bottom: null, maxH: 0,
    track: null, entryKey: null, generation: 0, epoch: -1,
    anchor: null, returnTo: null, liked: null, likeBusy: false,
  });
  let menuEl = $state(null);
  let pickerEl = $state(null);
  let goToEl = $state(null);
  const picker = $state({ open: false, x: 0, top: null, bottom: null, maxH: 0, track: null, trigger: null, autofocus: true });
  const goToMenu = $state({ open: false, x: 0, top: null, bottom: null, maxH: 0, trigger: null, autofocus: true });

  const submenus = createSubmenuHover({
    onOpen(id, { focus, trigger }) {
      if (id === "picker") return openPicker(trigger, focus);
      if (id === "goto") return openGoTo(trigger, focus);
      return false;
    },
    onClose(id) {
      if (id === "picker") picker.open = false;
      if (id === "goto") goToMenu.open = false;
    },
    onFocus(id) {
      if (id === "picker") focusFirstMenuItem(pickerEl);
      if (id === "goto") focusFirstMenuItem(goToEl);
    },
    getSubmenuRect(id) {
      if (id === "picker") return pickerEl?.getBoundingClientRect() ?? null;
      if (id === "goto") return goToEl?.getBoundingClientRect() ?? null;
      return null;
    },
  });

  const canAddToPlaylist = $derived(!presentation.name && writablePlaylists().length > 0);
  const menuIsTrack = $derived(!!menu.track?.uri?.startsWith("spotify:track:"));
  const menuIsEpisode = $derived(!!menu.track?.uri?.startsWith("spotify:episode:"));
  const menuPlayable = $derived((menuIsTrack || menuIsEpisode) && !menu.track?.unavailable);
  const menuLink = $derived(spotifyLink(menuIsEpisode ? "episode" : "track", menu.track?.id || menu.track?.uri));
  const menuArtists = $derived.by(() => {
    const track = menu.track;
    if (!track) return [];
    const names = track.artist_names ?? [];
    const ids = track.artist_ids ?? [];
    const linkable = names.map((name, i) => ({ name, id: ids[i] ?? "" })).filter((a) => a.id && a.name);
    if (linkable.length) return linkable;
    return track.artist_id ? [{ name: names[0] ?? "artist", id: track.artist_id }] : [];
  });
  const menuHasGoTo = $derived(menuIsTrack || (menuIsEpisode && !!menu.track?.album_id));
  const menuHasGroup2 = $derived(menuIsTrack && (canAddToPlaylist || personalConnected()));
  const menuHasGroup3 = $derived(menuIsTrack);
  const menuHasGroup4 = $derived(menuHasGoTo || !!menuLink);

  function closeMenus(returnFocus = false) {
    const hadFocus = !!menuEl?.contains(document.activeElement);
    submenus.reset();
    menu.generation += 1;
    menu.open = false;
    picker.open = false;
    goToMenu.open = false;
    if (returnFocus && hadFocus) {
      const target = menu.returnTo ?? menu.anchor;
      queueMicrotask(() => {
        if (target?.isConnected) target.focus({ preventScroll: true });
      });
    }
  }

  $effect(() => {
    session.username; committedQuery; committedSort;
    if (menu.open || picker.open || goToMenu.open) untrack(closeMenus);
  });
  $effect(() => () => { menu.generation += 1; submenus.destroy(); });

  function openMenuWith(placed, anchor, returnTo, entry) {
    const track = entry?.track;
    if (!track) return;
    const generation = ++menu.generation;
    const epoch = sessionEpoch();
    Object.assign(menu, placed, {
      open: true, anchor, returnTo, track, entryKey: entry.key, epoch,
      liked: null, likeBusy: false,
    });
    submenus.reset();
    picker.open = false;
    goToMenu.open = false;
    if (personalConnected() && track.uri?.startsWith("spotify:track:")) {
      api.getTrackPlaylists(track.uri)
        .then((refs) => {
          if (menu.open && menu.generation === generation && menu.epoch === sessionEpoch()) {
            menu.liked = (refs ?? []).some((ref) => ref.id === "liked");
          }
        })
        .catch(() => {});
    }
  }

  function openRowMenuBtn(e, entry) {
    e.stopPropagation();
    if (menu.open && menu.entryKey === entry.key && menu.anchor === e.currentTarget) {
      closeMenus();
      return;
    }
    const placed = placeAnchoredPopover(e.currentTarget.getBoundingClientRect(), MENU_MAX_H, { width: MENU_W });
    openMenuWith(placed, e.currentTarget, e.currentTarget, entry);
  }

  function onRowContextMenu(e, entry) {
    e.preventDefault();
    e.stopPropagation();
    e.currentTarget.focus?.({ preventScroll: true });
    const placed = placePointPopover(e.clientX, e.clientY, MENU_MAX_H, { width: MENU_W });
    openMenuWith(placed, null, e.currentTarget, entry);
  }

  function onRowKeyDown(e, entry) {
    if (e.key === "ContextMenu" || (e.shiftKey && e.key === "F10")) {
      e.preventDefault();
      e.stopPropagation();
      const rect = e.currentTarget.getBoundingClientRect();
      const placed = placePointPopover(rect.left + 48, rect.bottom, MENU_MAX_H, { width: MENU_W });
      openMenuWith(placed, null, e.currentTarget, entry);
      return;
    }
    if (e.key === "Enter" && !e.target?.closest?.("button, a")) {
      e.preventDefault();
      replay(entry);
    }
  }

  function onRowClick(e, entry) {
    if (e.target?.closest?.("button, a")) return;
    replay(entry);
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

  function openPicker(trigger, autofocus = true) {
    if (!trigger || !menu.track) return false;
    goToMenu.open = false;
    const placed = placeSubmenuPopover(trigger, 360, { width: 224, preferLeft: true, respectTopbar: true });
    Object.assign(picker, placed, { open: true, trigger, track: menu.track, autofocus });
    return true;
  }

  function openGoTo(trigger, autofocus = true) {
    if (!trigger || !menu.track) return false;
    picker.open = false;
    const count =
      (menuIsTrack ? 1 : 0) +
      (menuIsTrack && menu.track?.album_id ? 1 : 0) +
      (menuIsEpisode && menu.track?.album_id ? 1 : 0) +
      menuArtists.length;
    const placed = placeSubmenuPopover(trigger, Math.max(88, 36 * count + 16), {
      width: 228, preferLeft: true, respectTopbar: true,
    });
    Object.assign(goToMenu, placed, { open: true, trigger, autofocus });
    return true;
  }

  async function addToPlaylist(playlist) {
    if (!picker.track?.uri) return;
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
</script>

{#snippet placeholder(i)}
  <div class="hi-row sk-row" aria-hidden="true">
    <span class="sk" style="width:46px"></span>
    <span class="sk art"></span>
    <span class="sk-stack">
      <span class="sk a" style="width:{62 - ((i * 9) % 24)}%"></span>
      <span class="sk b" style="width:{30 - ((i * 5) % 11)}%"></span>
    </span>
    {#if colSource}<span class="sk" style="width:{86 - ((i * 13) % 34)}px"></span>{/if}
    {#if colPlayed}<span class="sk" style="width:52px"></span>{/if}
    <span></span>
  </div>
{/snippet}

<section class="view page history-page" class:dense style:--hi-cols={cols}>
  <header class="page-head history-head">
    <h1 class="page-title">Listening history</h1>
    <p class="sub">
      Playback on this computer · Kept locally
      {#if !showSummary && !error}
        <span class="hi-sub-count" aria-live="polite">
          · {#if !loaded}Loading…{:else if filtering}{countFormatter.format(total)} of {countFormatter.format(recorded)} {recorded === 1 ? "play" : "plays"}{:else}{countFormatter.format(recorded)} {recorded === 1 ? "play" : "plays"}{/if}
        </span>
      {/if}
    </p>
  </header>

  <div class="history-block-sentinel" bind:this={blockSentinel} aria-hidden="true"></div>
  <div class="history-block" class:stuck={blockStuck} class:solo={!hasList} bind:this={blockEl}>
    <div class="history-tools" class:no-summary={!showSummary}>
      {#if showSummary}
        <p class="detail-meta history-summary" aria-live="polite">
          {#if error}History unavailable
          {:else if !loaded}Loading…
          {:else if filtering}
            <span class="num">{countFormatter.format(total)}</span> of <span class="num">{countFormatter.format(recorded)}</span> {recorded === 1 ? "play" : "plays"}
          {:else}
            <span class="num">{countFormatter.format(recorded)}</span> {recorded === 1 ? "play" : "plays"}
          {/if}
        </p>
      {/if}
      <div class="history-control history-filter-control">
        <SearchField
          bind:value={query}
          placeholder="Song or artist"
          ariaLabel="Filter listening history"
          clearTitle="Clear filter"
          clearLabel="Clear filter"
          disabled={!!error}
          onkeydown={(e) => e.key === "Escape" && (query = "")}
        />
      </div>
      <div class="history-control history-sort-control">
        <Select label="Sort listening history" options={SORTS} value={sort} disabled={!!error} onchange={(v) => (sort = v)} />
      </div>
      {#if clearLabelled}
        <button class="pill warn" type="button" aria-label="Clear listening history" disabled={!loaded || !recorded} onclick={() => (confirmClear = true)}>Clear history</button>
      {:else}
        <button class="btn-round danger" type="button" title="Clear listening history" aria-label="Clear listening history" disabled={!loaded || !recorded} onclick={() => (confirmClear = true)}>
          <Icon name="trash" size={16} />
        </button>
      {/if}
    </div>

    {#if hasList}
      <div class="hi-head">
        {#if grouped && blockStuck && headDay}
          <span class="hi-running-day" aria-live="polite">{headDay}</span>
        {:else}
          <span class="hi-when-head">When</span>
        {/if}
        <span class="hi-track-head">Track</span>
        {#if colSource}<span>Source</span>{/if}
        {#if colPlayed}<span class="hi-played-head">Played</span>{/if}
        <span></span>
      </div>
    {/if}
  </div>

  {#if error}
    <div class="empty history-empty failed">
      <p class="h">History unavailable</p>
      <p class="why">{error}</p>
      <div class="actions"><button class="pill" onclick={reload}>Try again</button></div>
    </div>
  {:else if loaded && !total}
    <div class="empty history-empty">
      <p class="h">{filtering ? "No plays match that" : "Nothing played yet"}</p>
      <p>{filtering ? "Try another song title or artist." : "This history is separate from listening activity reported to Spotify."}</p>
      {#if filtering}
        <div class="actions"><button class="pill" type="button" onclick={() => (query = "")}><Icon name="x" size={13} /> Clear filter</button></div>
      {/if}
    </div>
  {:else}
    <div
      class="history-list"
      bind:this={bodyEl}
      onfocusin={retainRowFocus}
      onfocusout={releaseRowFocus}
      style="position: relative; overflow-anchor: none; contain: size layout style"
      style:height="{Math.max(loaded ? total : 10, 1) * ROW_H}px"
    >
      <div style="position: absolute; inset: 0 0 auto">
        {#if !loaded}
          {#each Array.from({ length: 12 }) as _, i (i)}{@render placeholder(i)}{/each}
        {:else}
          {#each visible as row (row.entry ? row.entry.key : `pending:${row.index}`)}
            <div style="position: absolute; left: 0; right: 0" style:top="{row.index * ROW_H}px">
              {#if !row.entry}
                {@render placeholder(row.index)}
              {:else}
                {@const srcTarget = colSource ? sourceRoute(row.entry.context) : null}
                {@const srcLabel = colSource ? sourceLabel(row.entry.context) : ""}
                <div class="hi-row" data-history-key={row.entry.key} class:opens-day={row.opensDay} class:heads-list={row.headsList} class:repeat={row.repeat}>
                  <!-- svelte-ignore a11y_no_noninteractive_tabindex, a11y_no_noninteractive_element_interactions -->
                  <div
                    class="hi-main"
                    role="row"
                    tabindex="0"
                    title={`Play ${row.entry.track.name}`}
                    onclick={(e) => onRowClick(e, row.entry)}
                    oncontextmenu={(e) => onRowContextMenu(e, row.entry)}
                    onkeydown={(e) => onRowKeyDown(e, row.entry)}
                  >
                    <time class="hi-when" datetime={row.entry.iso}>
                      {#if row.opensDay || !grouped}<span class="hi-day">{row.entry.dayLabel}</span>{/if}
                      <span class="hi-clock tnum">{row.entry.clock}</span>
                    </time>
                    <span class="hi-art">
                      <Cover src={row.entry.track.cover_url} id={row.entry.track.album_id || row.entry.track.uri} name={row.entry.track.name} size={36} />
                      <span class="hi-go" aria-hidden="true"><Icon name="play" size={13} /></span>
                    </span>
                    <span class="hi-copy">
                      <strong>{row.entry.track.name}</strong>
                      <span>{row.entry.artists}</span>
                    </span>
                    {#if colSource}
                      {#if srcTarget && srcLabel}
                        <button
                          type="button"
                          class="hi-source hi-source-link"
                          title={`Open ${srcLabel}`}
                          onclick={(e) => openSource(e, row.entry)}
                        >{srcLabel}</button>
                      {:else}
                        <span class="hi-source">{srcLabel}</span>
                      {/if}
                    {/if}
                    {#if colPlayed}
                      <span class="hi-played" title={row.entry.heardTitle}>
                        <span class="sr-only">{row.entry.completed ? "Played in full, " : "Partial play, "}</span>
                        <span class="hi-rail" aria-hidden="true"><i style:width="{row.entry.heardPct}%"></i></span>
                        <span class="hi-heard tnum">{row.entry.heardTime}</span>
                      </span>
                    {/if}
                    <span class="hi-more">
                      <button
                        type="button"
                        title="More options"
                        aria-label="More options"
                        aria-haspopup="menu"
                        aria-expanded={menu.open && menu.entryKey === row.entry.key}
                        onclick={(e) => openRowMenuBtn(e, row.entry)}
                      >
                        <Icon name="more" size={15} />
                      </button>
                    </span>
                  </div>
                </div>
              {/if}
            </div>
          {/each}
        {/if}
      </div>
    </div>
  {/if}
</section>

<ConfirmDialog
  open={confirmClear}
  title="Clear listening history?"
  message="This permanently removes every locally recorded play."
  confirmLabel="Clear history"
  busyLabel="Clearing…"
  busy={clearing}
  error={clearError}
  onConfirm={clearAll}
  onCancel={() => (confirmClear = false)}
/>

{#if menu.open}
  <Menu
    class="track-menu"
    placement={menu}
    anchor={menu.anchor}
    returnTo={menu.returnTo ?? menu.anchor}
    group
    {submenus}
    bind:element={menuEl}
    label="Track actions"
    onclose={closeMenus}
  >
    <div class="menu-scroll" use:scrollbar style:max-height="{menu.maxH}px">
      <div class="menu-split" role="group" aria-label="Queue actions">
        <button
          class="menu-item menu-split-primary"
          role="menuitem"
          disabled={!menuPlayable}
          onclick={() => runMenuAction((t) => api.playNext(t, "history").catch(() => {}))}
        >
          <Icon name="play-next" size={16} /><span class="menu-label">Play next</span>
        </button>
        <span class="menu-split-sep" aria-hidden="true"></span>
        <button
          class="menu-item menu-split-secondary"
          role="menuitem"
          title="Add to end of Up Next"
          aria-label="Add to queue"
          disabled={!menuPlayable}
          onclick={() => runMenuAction((t) => api.addQueue(t, "history").catch(() => {}))}
        >
          <Icon name="queue-add" size={15} /><span>Queue</span>
        </button>
      </div>

      {#if menuHasGroup2}
        <div class="menu-sep" role="separator"></div>
        {#if canAddToPlaylist && menuIsTrack}
          <button
            class="menu-item"
            aria-haspopup="menu"
            aria-expanded={picker.open}
            onpointerenter={(e) => submenus.enterTrigger("picker", e)}
            onpointerleave={(e) => submenus.leaveTrigger("picker", e)}
            onclick={(e) => submenus.openClick("picker", e.currentTarget)}
            onkeydown={(e) => submenus.onTriggerKeyDown("picker", e)}
          >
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
        <button class="menu-item" onclick={() => runMenuAction((t) => openCredits(t))}>
          <Icon name="credits" size={16} /><span class="menu-label">View credits</span>
        </button>
      {/if}

      {#if menuHasGroup4}
        <div class="menu-sep" role="separator"></div>
        {#if menuHasGoTo}
          <button
            class="menu-item"
            aria-haspopup="menu"
            aria-expanded={goToMenu.open}
            onpointerenter={(e) => submenus.enterTrigger("goto", e)}
            onpointerleave={(e) => submenus.leaveTrigger("goto", e)}
            onclick={(e) => submenus.openClick("goto", e.currentTarget)}
            onkeydown={(e) => submenus.onTriggerKeyDown("goto", e)}
          >
            <Icon name="goto" size={16} /><span class="menu-label">Go to</span>
            <span class="chev"><Icon name="forward" size={14} /></span>
          </button>
        {/if}
        {#if menuLink}
          <CopyLinkItem link={menuLink} close={closeMenus} />
        {/if}
      {/if}
    </div>
  </Menu>
{/if}

{#if picker.open}
  <Menu
    class="track-submenu submenu"
    placement={picker}
    returnTo={picker.trigger}
    group
    submenu
    autofocus={picker.autofocus}
    bind:element={pickerEl}
    label="Add to playlist"
    onpointerenter={(e) => submenus.enterSubmenu("picker", e)}
    onpointerleave={(e) => submenus.leaveSubmenu("picker", e)}
    onclose={() => {
      picker.open = false;
      submenus.notifyClosed("picker");
    }}
  >
    <div class="menu-scroll" use:scrollbar style:max-height="{picker.maxH}px">
      {#each writablePlaylists() as pl (pl.id)}
        <button class="menu-item" title={pl.name} onclick={() => addToPlaylist(pl)}><span class="menu-label">{pl.name}</span></button>
      {/each}
    </div>
  </Menu>
{/if}

{#if goToMenu.open && menu.track}
  <Menu
    class="track-submenu submenu"
    placement={goToMenu}
    returnTo={goToMenu.trigger}
    group
    submenu
    autofocus={goToMenu.autofocus}
    bind:element={goToEl}
    label="Go to"
    onpointerenter={(e) => submenus.enterSubmenu("goto", e)}
    onpointerleave={(e) => submenus.leaveSubmenu("goto", e)}
    onclose={() => {
      goToMenu.open = false;
      submenus.notifyClosed("goto");
    }}
  >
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
  .history-page { padding-top: var(--s3); --hi-gap: var(--s4); }
  .history-page.dense { --hi-gap: var(--s3); }
  .history-head .sub { max-width: 520px; color: var(--fg-2); font-size: var(--t-13); line-height: 1.45; }
  .history-block-sentinel { height: 0; pointer-events: none; }
  .history-block { position: sticky; top: var(--topbar-h); z-index: 21; margin-bottom: var(--s2); background: transparent; }
  .history-tools { display: flex; align-items: center; gap: var(--s4); height: 56px; }
  .history-block.solo.stuck .history-tools { box-shadow: inset 0 -1px 0 var(--line-2); }
  .history-summary { flex: 1 1 0; min-width: 0; overflow: hidden; white-space: nowrap; text-overflow: ellipsis; color: var(--fg-2); }
  .history-summary .num { color: var(--count); font-weight: var(--w-med); }
  .history-control { display: flex; align-items: center; min-width: 0; }
  .history-filter-control { flex: 0 0 300px; }
  .history-tools.no-summary .history-filter-control { flex: 1 1 0; }
  .history-filter-control :global(.field) { flex: 1; }
  .history-sort-control { flex: 0 0 140px; }
  .history-sort-control :global(.sel-btn) { height: 32px; width: 100%; }
  .hi-head {
    display: grid; grid-template-columns: var(--hi-cols); align-items: center; gap: var(--hi-gap);
    height: 32px; padding: 0 var(--s3); font-family: var(--font-small);
    font-size: var(--t-caps); font-weight: var(--w-semi); letter-spacing: var(--track-caps);
    text-transform: uppercase; color: var(--label); box-shadow: inset 0 -1px 0 var(--line);
    transition: box-shadow var(--d2) var(--ease);
  }
  .history-block.stuck .hi-head { box-shadow: inset 0 -1px 0 var(--line-2); }
  .hi-when-head { grid-column: 1; }
  .hi-track-head { grid-column: 3; }
  .hi-played-head { text-align: right; }
  .hi-running-day { grid-column: 1 / 3; min-width: 0; font-family: var(--font-text); font-size: var(--t-12); font-weight: var(--w-med); letter-spacing: normal; text-transform: none; color: var(--fg); white-space: nowrap; overflow: hidden; text-overflow: ellipsis; }
  .history-empty { max-width: none; min-height: 132px; margin: 0; padding: var(--s6) var(--s3); }
  .hi-row { position: relative; height: var(--row-h); contain: layout style; }
  .history-list :global(.sk-row) { --cols: var(--hi-cols); --tl-gap: var(--hi-gap); }
  .hi-main {
    display: grid; grid-template-columns: var(--hi-cols); align-items: center; gap: var(--hi-gap);
    width: 100%; height: var(--row-h); padding: 0 var(--s3); border-radius: var(--r2); text-align: left;
    cursor: pointer;
    transition: background-color var(--d1) var(--ease);
  }
  .hi-main:hover { background: var(--pool), var(--pool-rest); }
  :global(:root[data-kbd-nav]) .hi-main:focus-visible { box-shadow: var(--focus-ring-inset); }
  .hi-row.opens-day::before { content: ""; position: absolute; inset: 0 0 auto; height: 1px; background: var(--rule-accent); }
  .hi-row.opens-day .hi-main { border-radius: 0 0 var(--r2) var(--r2); }
  .hi-row.opens-day.heads-list::before { content: none; }
  .hi-row.opens-day.heads-list .hi-main { border-radius: var(--r2); }
  .hi-when { position: relative; display: grid; align-content: center; min-width: 0; height: 100%; }
  .hi-day { position: absolute; top: 3px; left: 0; max-width: 100%; font-family: var(--font-small); font-size: var(--t-11); font-weight: var(--w-semi); color: var(--fg); white-space: nowrap; overflow: hidden; text-overflow: ellipsis; }
  .hi-clock { font-family: var(--font-small); font-size: var(--t-12); color: var(--fg-3); white-space: nowrap; transition: color var(--d1) var(--ease); }
  .hi-row.opens-day .hi-when { align-content: end; padding-bottom: 6px; }
  .hi-art { position: relative; display: block; flex: none; width: 36px; height: 36px; }
  .hi-go { position: absolute; inset: 0; z-index: 1; display: grid; place-items: center; border-radius: var(--r1); background: color-mix(in srgb, var(--bg-0) 55%, transparent); color: var(--fg); opacity: 0; transition: opacity var(--d1) var(--ease); }
  .hi-main:hover .hi-go, :global(:root[data-kbd-nav]) .hi-main:focus-visible .hi-go { opacity: 1; }
  .hi-copy { display: grid; gap: 3px; min-width: 0; }
  .hi-copy strong, .hi-copy > span, .hi-source { overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
  .hi-copy strong { font-size: var(--t-13); font-weight: var(--w-med); color: var(--fg); transition: color var(--d1) var(--ease); }
  .hi-copy > span { font-size: var(--t-11); color: var(--fg-2); }
  .hi-main:hover :is(.hi-clock, .hi-copy > span, .hi-source, .hi-heard) { color: var(--fg-1); }
  .hi-row.repeat :global(.art) { opacity: 0.45; transition: opacity var(--d1) var(--ease); }
  .hi-row.repeat .hi-main:hover :global(.art) { opacity: 0.8; }
  .hi-row.repeat .hi-copy strong { color: var(--fg-1); font-weight: var(--w-body); }
  .hi-row.repeat .hi-main:hover .hi-copy strong { color: var(--fg); }
  .hi-row.repeat .hi-art::before { content: ""; position: absolute; left: calc(50% - 0.5px); top: calc((var(--row-h) - 36px) * -1); height: calc(var(--row-h) - 36px); width: 1px; background: var(--line-2); }
  .hi-source { min-width: 0; font-size: var(--t-12); color: var(--fg-2); text-align: left; transition: color var(--d1) var(--ease); }
  .hi-source:empty::before { content: "—"; color: var(--fg-3); }
  .hi-source-link {
    justify-self: start; max-width: 100%;
    text-decoration: underline transparent 1px; text-underline-offset: 3px;
    transition: color var(--d1) var(--ease), text-decoration-color var(--d1) var(--ease);
  }
  .hi-source-link:hover, :global(:root[data-kbd-nav]) .hi-source-link:focus-visible {
    color: var(--fg);
    text-decoration-color: color-mix(in srgb, var(--accent) 72%, transparent);
  }
  .hi-more { display: grid; place-items: center; }
  .hi-more button {
    display: grid; place-items: center; width: 28px; height: 28px; flex: none;
    border-radius: var(--rf); color: var(--fg-2); opacity: 0;
    transition: color var(--d1) var(--ease), opacity var(--d1) var(--ease), background-color var(--d1) var(--ease);
  }
  .hi-main:hover .hi-more button,
  .hi-more button[aria-expanded="true"],
  :global(:root[data-kbd-nav]) .hi-more button:focus-visible { opacity: 1; }
  .hi-more button:hover { color: var(--fg); background: var(--hover-2); }
  .menu-scroll { padding: var(--s1); overflow-y: auto; overscroll-behavior: contain; }
  :global(.menu.track-menu), :global(.menu.track-submenu) { padding: 0; }
  :global(.menu.track-menu) { width: 264px; min-width: 0; max-width: calc(100vw - 16px); }
  .hi-played { display: grid; grid-template-columns: 52px minmax(0, 1fr); align-items: center; gap: var(--s3); }
  .hi-rail { display: block; width: 52px; height: 3px; border-radius: var(--rf); background: rgba(255, 255, 255, 0.13); overflow: hidden; }
  .hi-rail i { display: block; min-width: 3px; height: 100%; border-radius: inherit; background-image: var(--accent-grad); background-size: 52px 100%; background-repeat: no-repeat; }
  .hi-heard { font-family: var(--font-small); font-size: var(--t-12); color: var(--fg-2); text-align: right; white-space: nowrap; transition: color var(--d1) var(--ease); }
</style>
