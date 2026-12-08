<script>
  import { onMount, tick, untrack } from "svelte";
  import {
    initEvents,
    route,
    loadDetail,
    detail,
    detailSlot,
    isCollectionRoute,
    libraryState,
    playback,
    credits,
    togglePlay,
    focusSearch,
    isLoggedOut,
    goBack,
    goForward,
    navigate,
    ui,
    api,
    maybeBackfillLazyQueue,
    presentation,
    setPlayheadVisible,
  } from "./lib/state.svelte.js";
  import IconSprite from "./components/IconSprite.svelte";
  import Icon from "./components/Icon.svelte";
  import Sidebar from "./components/Sidebar.svelte";
  import PlayerBar from "./components/PlayerBar.svelte";
  import TopBar from "./components/TopBar.svelte";
  import CreditsDialog from "./components/CreditsDialog.svelte";
  import NowPlayingPanel from "./components/NowPlayingPanel.svelte";
  import Ambient from "./components/Ambient.svelte";
  import GlassRim from "./components/GlassRim.svelte";
  import { scrollbar } from "./lib/scrollbar.js";
  import { watchPool } from "./lib/pool.js";
  import { frost, shiftHaze } from "./lib/ambient.svelte.js";
  import { panelLayout, snapPanel } from "./lib/layout.js";
  import { panel, setPanelWidth, nowPlayingShown } from "./lib/panel.svelte.js";
  import { startPanelDrag } from "./lib/panel-drag.js";
  import { spaceControlsPlayback } from "./lib/playback-shortcuts.js";
  import { installKeyboardNav } from "./lib/keyboard-nav.js";
  import { devicesEnabled, watchPersonal } from "./lib/personal.svelte.js";
  import { watchSoloist, requestBannerSoloistSwitch } from "./lib/soloist.svelte.js";
  import { setMeterActivity } from "./lib/vu-meter.js";
  import { os, frame, watchFrame } from "./lib/window-frame.svelte.js";
  import { startUpdateChecks } from "./lib/updates.svelte.js";
  import LibraryView from "./views/LibraryView.svelte";
  import CollectionGridView from "./views/CollectionGridView.svelte";
  import LikedSongsView from "./views/LikedSongsView.svelte";
  import PlaylistView from "./views/PlaylistView.svelte";
  import RadioView from "./views/RadioView.svelte";
  import AlbumView from "./views/AlbumView.svelte";
  import ArtistView from "./views/ArtistView.svelte";
  import DiscographyView from "./views/DiscographyView.svelte";
  import SearchView from "./views/SearchView.svelte";
  import SearchSongsView from "./views/SearchSongsView.svelte";
  import QueueView from "./views/QueueView.svelte";
  import SettingsView from "./views/SettingsView.svelte";
  import HistoryView from "./views/HistoryView.svelte";
  import LoginView from "./views/LoginView.svelte";
  import PodcastView from "./views/PodcastView.svelte";
  import ProfileView from "./views/ProfileView.svelte";

  onMount(() => {
    let disposed = false;
    let stopUpdates;
    void initEvents().then(() => {
      if (!disposed && !presentation.name) stopUpdates = startUpdateChecks();
    });
    return () => {
      disposed = true;
      stopUpdates?.();
    };
  });

  document.documentElement.dataset.os = os;
  $effect(() => watchFrame());
  $effect(() => watchPool());
  $effect(() => watchPersonal());
  $effect(() => watchSoloist());

  let trackEditor = null;
  const loadTrackEditor = () => (trackEditor ??= import("./views/TrackEditorView.svelte"));

  // Publish content pane width so TrackList columns stay synchronized with panel open/close.
  let paneEl = $state(null);
  $effect(() => {
    const node = paneEl;
    if (!node) return;
    const observer = new ResizeObserver(([entry]) => {
      const width = Math.round(entry.contentRect.width);
      if (width !== ui.paneWidth) ui.paneWidth = width;
      relayoutPanel();
    });
    observer.observe(node);
    ui.paneWidth = Math.round(node.getBoundingClientRect().width);
    return () => observer.disconnect();
  });

  const GUTTER = 8; // app.css --gutter
  let paneStart =
    2 * GUTTER + (parseFloat(getComputedStyle(document.documentElement).getPropertyValue("--sidebar-w")) || 240);
  const measurePanel = () =>
    panelLayout({
      width: window.innerWidth,
      height: window.innerHeight,
      start: paneStart,
      gutter: GUTTER,
      dpr: frame.dpr,
      user: panel.width,
    });
  const first = measurePanel();
  let box = $state(first);
  panel.fits = first.fits;

  function relayoutPanel() {
    if (paneEl) paneStart = paneEl.getBoundingClientRect().left;
    const next = measurePanel();
    if (next.fits !== panel.fits) panel.fits = next.fits;
    if (next.width !== box.width || next.min !== box.min || next.max !== box.max) box = next;
  }

  $effect(() => {
    panel.width;
    frame.dpr;
    untrack(relayoutPanel);
  });
  $effect(() => {
    window.addEventListener("resize", relayoutPanel);
    return () => window.removeEventListener("resize", relayoutPanel);
  });

  // Panel resize handle.
  let dragWidth = $state(null);
  const shownWidth = $derived(dragWidth ?? box.width);
  let cancelPanelDrag = null;

  $effect(() => {
    if (!nowPlayingShown()) cancelPanelDrag?.();
    return () => cancelPanelDrag?.();
  });

  function keepPanelWidth(width) {
    const before = shownWidth;
    setPanelWidth(width);
    relayoutPanel();
    finishPanelWidth(before);
  }

  function finishPanelWidth(before = shownWidth) {
    dragWidth = null;
    if (box.width !== before) shiftHaze(window.innerWidth - box.width);
    shiftHaze(null);
  }

  function resizePanel(event) {
    if (event.button !== 0 || event.isPrimary === false || cancelPanelDrag) return;
    event.preventDefault();
    const from = box.width;
    panel.resizing = true;
    cancelPanelDrag = startPanelDrag(event, {
      width: from,
      min: box.min,
      max: box.max,
      dpr: frame.dpr,
      onChange(width) {
        if (width === shownWidth) return;
        dragWidth = width;
        shiftHaze(window.innerWidth - width);
      },
      onEnd(commit) {
        cancelPanelDrag = null;
        if (commit && dragWidth != null && dragWidth !== from) keepPanelWidth(dragWidth);
        else finishPanelWidth();
        panel.resizing = false;
      },
    });
  }

  function nudgePanel(event) {
    if (event.ctrlKey || event.metaKey || event.altKey) return;
    const step = { ArrowLeft: 16, ArrowRight: -16 }[event.key];
    if (event.key === "Home") {
      event.preventDefault();
      keepPanelWidth(null);
    } else if (step) {
      event.preventDefault();
      keepPanelWidth(snapPanel(Math.min(box.max, Math.max(box.min, box.width + step)), frame.dpr));
    }
  }

  // Per-route scroll memory and lean async restoration.
  let scrollEl = $state(null);
  const SCROLL_MEMORY_MAX = 50;
  const scrollMemory = new Map();
  let lastRouteKey = null;
  let pendingRestoreKey = null;

  const routeKey = () => `${route.name}\u0000${route.id ?? ""}\u0000${route.param ?? ""}`;

  function remember(key, offset) {
    scrollMemory.delete(key);
    scrollMemory.set(key, offset);
    if (scrollMemory.size > SCROLL_MEMORY_MAX) {
      scrollMemory.delete(scrollMemory.keys().next().value);
    }
  }

  const routeContentPending = $derived.by(() => {
    const { name, id } = route;
    const slot = detailSlot(name);
    if (slot) return !detail.error && detail[slot]?.id !== id;
    return name === "library" && !libraryState.loaded;
  });

  $effect.pre(() => {
    const key = routeKey();
    const node = scrollEl;
    const previous = lastRouteKey;
    lastRouteKey = key;
    if (!node || previous === null || previous === key) return;
    pendingRestoreKey = key;
    node.scrollTop = 0;
  });

  $effect(() => {
    const node = scrollEl;
    if (!node) return;
    const onScroll = () => {
      if (lastRouteKey === null || lastRouteKey === pendingRestoreKey) return;
      remember(lastRouteKey, node.scrollTop);
    };
    node.addEventListener("scroll", onScroll, { passive: true });
    return () => node.removeEventListener("scroll", onScroll);
  });

  let recheckRestore = null;
  $effect(() => {
    routeContentPending;
    if (recheckRestore) tick().then(() => recheckRestore?.());
  });

  $effect(() => {
    const key = routeKey();
    const node = scrollEl;
    if (!node) return;
    const target = scrollMemory.get(key) ?? 0;
    let disposed = false;
    let observer = null;

    function domPending() {
      if (routeContentPending) return true;
      const name = route.name;
      if (name === "show" || name === "episode") return !!node.querySelector('.podcast-page[aria-busy="true"]');
      return (name === "history" || name === "liked") && !!node.querySelector(".sk-row");
    }
    function stopWaiting() {
      observer?.disconnect();
      observer = null;
      if (recheckRestore === check) recheckRestore = null;
      if (pendingRestoreKey === key) pendingRestoreKey = null;
    }
    function check() {
      if (disposed || pendingRestoreKey !== key) return;
      const range = Math.max(0, node.scrollHeight - node.clientHeight);
      if (range >= target || !domPending()) {
        stopWaiting();
        node.scrollTo({ top: Math.min(target, range), behavior: "instant" });
      }
    }
    function cancelForUser() {
      if (pendingRestoreKey !== key) return;
      stopWaiting();
      remember(key, node.scrollTop);
    }
    const onKey = (e) => {
      if (["ArrowDown", "ArrowUp", "PageDown", "PageUp", "Home", "End", " "].includes(e.key) &&
        (node.contains(document.activeElement) || document.activeElement === document.body)) cancelForUser();
    };
    const onScrollbar = (e) => {
      if (e.target.closest?.(".sb")?.previousElementSibling === node) cancelForUser();
    };

    node.addEventListener("wheel", cancelForUser, { passive: true });
    node.addEventListener("touchstart", cancelForUser, { passive: true });
    window.addEventListener("keydown", onKey, true);
    window.addEventListener("pointerdown", onScrollbar, true);
    window.addEventListener("wheel", onScrollbar, { passive: true });
    recheckRestore = check;

    tick().then(() => {
      if (disposed || pendingRestoreKey !== key) return;
      check();
      if (pendingRestoreKey !== key) return;
      observer = new ResizeObserver(check);
      observer.observe(node);
      for (const child of node.children) observer.observe(child);
    });

    return () => {
      disposed = true;
      stopWaiting();
      node.removeEventListener("wheel", cancelForUser);
      node.removeEventListener("touchstart", cancelForUser);
      window.removeEventListener("keydown", onKey, true);
      window.removeEventListener("pointerdown", onScrollbar, true);
      window.removeEventListener("wheel", onScrollbar);
    };
  });

  $effect(() => {
    playback.current_index;
    playback.queue.length;
    untrack(() => maybeBackfillLazyQueue().catch(() => {}));
  });

  // Shared focus + visibility signals for meters, playhead, and remote devices.
  $effect(() => installKeyboardNav());
  $effect(() => {
    ui.windowFocused = document.hasFocus();
    const on = () => (ui.windowFocused = true);
    const off = () => (ui.windowFocused = false);
    window.addEventListener("focus", on);
    window.addEventListener("blur", off);
    return () => {
      window.removeEventListener("focus", on);
      window.removeEventListener("blur", off);
    };
  });
  $effect(() => {
    setMeterActivity(playback.playing && ui.windowFocused && frame.visible);
    return () => setMeterActivity(false);
  });
  $effect(() => {
    const seen = frame.visible;
    untrack(() => setPlayheadVisible(seen));
  });
  $effect(() => {
    if (!devicesEnabled()) return;
    const seen = frame.visible;
    api.setWindowVisible(seen).catch(() => {});
    const onFocus = () => api.setWindowVisible(frame.visible, true).catch(() => {});
    window.addEventListener("focus", onFocus);
    return () => window.removeEventListener("focus", onFocus);
  });

  const bannerError = $derived(ui.error ?? playback.error);
  const legacyKeyRefused = $derived(
    typeof bannerError === "string" && bannerError.includes("legacy playback keys"),
  );
  function dismissBanner() {
    ui.error = null;
    playback.error = null;
  }

  $effect(() => {
    const { name, id } = route;
    untrack(() => loadDetail(name, id));
  });

  // Global shortcuts (hardware media keys are owned by OS media session).
  $effect(() => {
    function onKey(e) {
      const t = e.target;
      const typing =
        t && (t.tagName === "INPUT" || t.tagName === "TEXTAREA" || t.tagName === "SELECT" || t.isContentEditable);
      if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === "f") {
        e.preventDefault();
        focusSearch();
        return;
      }
      if (e.altKey && (e.key === "ArrowLeft" || e.key === "ArrowRight")) {
        e.preventDefault();
        (e.key === "ArrowLeft" ? goBack : goForward)();
        return;
      }
      if (typing) return;
      if ((e.ctrlKey || e.metaKey) && (e.key === "ArrowRight" || e.key === "ArrowLeft")) {
        e.preventDefault();
        (e.key === "ArrowRight" ? api.next : api.previous)().catch(() => {});
        return;
      }
      if (spaceControlsPlayback(e)) {
        e.preventDefault();
        togglePlay();
      }
    }
    function onMouseUp(e) {
      if (e.button === 3) { e.preventDefault(); goBack(); }
      else if (e.button === 4) { e.preventDefault(); goForward(); }
    }
    window.addEventListener("keydown", onKey);
    window.addEventListener("mouseup", onMouseUp);
    return () => {
      window.removeEventListener("keydown", onKey);
      window.removeEventListener("mouseup", onMouseUp);
    };
  });
</script>

<IconSprite />
<Ambient />

<div
  class="app"
  class:has-panel={nowPlayingShown()}
  style:--np-w="{shownWidth}px"
  data-tauri-drag-region
>
  <Sidebar />

  <main class="pane glass-pane" bind:this={paneEl} use:frost>
    <div class="scroll" bind:this={scrollEl} use:scrollbar={{ top: 52 }}>
      <TopBar />

      {#if bannerError}
        <div class="error-banner glass-card" role="alert">
          <span class="error-text">{bannerError}</span>
          {#if legacyKeyRefused}
            <button class="pill accent" onclick={() => {
              navigate("settings", "playback-engine");
              if (route.name === "settings" && route.id === "playback-engine") {
                dismissBanner();
                requestBannerSoloistSwitch();
              }
            }}>
              Switch to Spotify Soloist
            </button>
          {/if}
          <button class="btn-round" title="Dismiss" onclick={dismissBanner}>
            <Icon name="x" size={14} />
          </button>
        </div>
      {/if}

      {#if isLoggedOut() && route.name !== "settings"}
        <LoginView />
      {:else if route.name === "library"}
        <LibraryView />
      {:else if isCollectionRoute(route.name)}
        <CollectionGridView />
      {:else if route.name === "search"}
        <SearchView />
      {:else if route.name === "search-songs"}
        <SearchSongsView />
      {:else if route.name === "liked"}
        <LikedSongsView />
      {:else if route.name === "playlist"}
        <PlaylistView />
      {:else if route.name === "radio"}
        <RadioView />
      {:else if route.name === "album"}
        <AlbumView />
      {:else if route.name === "artist"}
        <ArtistView />
      {:else if route.name === "discography"}
        <DiscographyView />
      {:else if route.name === "show" || route.name === "episode"}
        <PodcastView />
      {:else if route.name === "profile"}
        <ProfileView />
      {:else if route.name === "queue"}
        <QueueView />
      {:else if route.name === "history"}
        <HistoryView />
      {:else if route.name === "track-editor"}
        {#await loadTrackEditor() then { default: TrackEditorView }}
          <TrackEditorView />
        {/await}
      {:else if route.name === "settings"}
        <SettingsView />
      {/if}
    </div>
    <GlassRim />
  </main>

  <NowPlayingPanel open={nowPlayingShown()} />
  {#if nowPlayingShown()}
    <!-- svelte-ignore a11y_no_noninteractive_tabindex, a11y_no_noninteractive_element_interactions -->
    <div
      class="np-resize"
      class:dragging={dragWidth !== null}
      role="separator"
      aria-orientation="vertical"
      aria-label="Now playing width"
      aria-valuemin={Math.round(box.min)}
      aria-valuemax={Math.round(box.max)}
      aria-valuenow={Math.round(shownWidth)}
      tabindex="0"
      onpointerdown={resizePanel}
      ondblclick={() => keepPanelWidth(null)}
      onkeydown={nudgePanel}
    ></div>
  {/if}

  <PlayerBar />
</div>

{#if credits.open}
  <CreditsDialog />
{/if}

<style>
  .error-banner {
    position: relative;
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: var(--s4);
    margin: 0 var(--s6);
    padding: var(--s2) var(--s3);
    border-radius: var(--r2);
    background: var(--glass-sheen), var(--danger-wash);
    color: var(--danger);
    font-size: var(--t-12);
  }
  .error-text { min-width: 0; line-height: 1.4; overflow-wrap: anywhere; user-select: text; }
  .error-banner .btn-round { flex-shrink: 0; }
</style>
