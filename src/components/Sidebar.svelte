<script>
  import { untrack } from "svelte";
  import {
    route,
    navigate,
    navigateArtist,
    library,
    libraryState,
    libraryRailEntries,
    hydrateLibraryCovers,
    followed,
    loadFollowedArtists,
    insertPlaylist,
    api,
    playback,
    session,
    ui,
    createLibraryFolder,
    renameLibraryFolder,
    deleteLibraryFolder,
    moveLibraryItem,
    presentation,
    libraryKind,
    isWritablePlaylist,
  } from "../lib/state.svelte.js";
  import { cancelRailDrag, pressLibraryItem, pulseRailTarget, railDrag, trackDrag } from "../lib/dnd.svelte.js";
  import { findFolder, folderContents, moveItem, parentOf, playlistIds } from "../lib/library-tree.js";
  import { isFolderOrDescendant, isRailReorderNoop, resolveRailTarget } from "../lib/sidebar-dnd.js";
  import { watchScrollFrame, collectIndices } from "../lib/virtual.svelte.js";
  import Icon from "./Icon.svelte";
  import Cover from "./Cover.svelte";
  import LikedMark from "./LikedMark.svelte";
  import Menu from "./Menu.svelte";
  import SearchField from "./SearchField.svelte";
  import ConfirmDialog from "./ConfirmDialog.svelte";
  import PlaylistMergeDialog from "./PlaylistMergeDialog.svelte";
  import MoveToFolder from "./MoveToFolder.svelte";
  import PlaylistActions from "./PlaylistActions.svelte";
  import { scrollbar } from "../lib/scrollbar.js";
  import PlaylistRailRow from "./PlaylistRailRow.svelte";
  import GlassRim from "./GlassRim.svelte";
  import {
    pins,
    loadPins,
    isPinned,
    openFolder,
    toggleFolder,
    reorderPins,
    reorderRailItem,
    resetCustomOrder,
  } from "../lib/pins.svelte.js";
  import { avatar, loadAvatar } from "../lib/avatar.svelte.js";
  import { frost, haze } from "../lib/ambient.svelte.js";
  import { updates, installUpdate, restartUpdate } from "../lib/updates.svelte.js";

  // Two-slot tone crossfade for selected rail row light.
  let railTone = $state({ a: "", b: "", onB: false });
  $effect(() => {
    const tone = haze.tone;
    if (!tone) return;
    untrack(() => {
      const t = railTone;
      if (!t.a) railTone = { a: tone, b: tone, onB: false };
      else if (tone !== (t.onB ? t.b : t.a)) railTone = t.onB ? { a: tone, b: t.b, onB: false } : { a: t.a, b: tone, onB: true };
    });
  });

  let creating = $state(null), newName = $state(""), field = $state(null);
  let libList = $state(null), railBody = $state(null);
  let rowProbe = $state(null), folderProbe = $state(null), createProbe = $state(null);
  const railHeights = $state({ row: 0, folder: 0, create: 0 });
  let railFirst = $state(0), railLast = $state(20), focusedKey = $state("");
  let fadeTop = $state(false), fadeBottom = $state(false);
  let filtering = $state(false), filterQuery = $state(""), filterInput = $state(null);

  const coverRows = new Map();
  let coverObserver = null;
  function observeCover(node, id) {
    let current = id || null;
    if (current) {
      coverRows.set(node, current);
      coverObserver?.observe(node);
    }
    return {
      update(nextId) {
        const next = nextId || null;
        if (next === current) return;
        if (current) {
          coverObserver?.unobserve(node);
          coverRows.delete(node);
        }
        current = next;
        if (current) {
          coverRows.set(node, current);
          coverObserver?.observe(node);
        }
      },
      destroy() {
        if (current) {
          coverObserver?.unobserve(node);
          coverRows.delete(node);
          current = null;
        }
      },
    };
  }
  $effect(() => {
    const root = libList;
    if (!root || !session.username) return;
    const observer = new IntersectionObserver((entries) => {
      const ids = entries.filter((e) => e.isIntersecting).map((e) => coverRows.get(e.target)).filter(Boolean);
      if (ids.length) hydrateLibraryCovers(ids).catch(() => {});
    }, { root });
    coverObserver = observer;
    for (const node of coverRows.keys()) observer.observe(node);
    return () => { observer.disconnect(); coverObserver = null; };
  });

  let mode = $state("playlists");
  const MODES = [["playlists", "Playlists"], ["artists", "Artists"], ["podcasts", "Podcasts"]];
  const FILTER_LABEL = {
    playlists: ["Filter library", "Filter library"],
    artists: ["Filter followed artists", "Filter artists"],
    podcasts: ["Filter saved podcasts", "Filter podcasts"],
  };

  $effect(() => { loadPins(session.username); });
  $effect(() => { loadAvatar(session.username); });
  const filteredLibrary = $derived(libraryRailEntries(library, libraryState.tree, pins.ids, filterQuery, pins.folders, pins.order));
  const writable = $derived(!presentation.name);
  const showLiked = $derived(writable && (!filterQuery.trim() || "liked songs".includes(filterQuery.trim().toLocaleLowerCase())));

  // Lazy-loaded saved podcasts collection.
  const podcasts = $state({ shows: [], loaded: false, loading: false, error: "" });
  let podcastGeneration = 0;
  $effect(() => {
    session.username;
    untrack(() => {
      podcastGeneration++;
      Object.assign(podcasts, { shows: [], loaded: false, loading: false, error: "" });
    });
  });
  async function loadShows() {
    if (podcasts.loading || !session.username) return;
    const gen = podcastGeneration;
    podcasts.loading = true;
    podcasts.error = "";
    try {
      const shows = await api.browseSavedShows();
      if (gen !== podcastGeneration) return;
      podcasts.shows = Array.isArray(shows) ? shows.filter((s) => s?.id) : [];
      podcasts.loaded = true;
    } catch (reason) {
      if (gen === podcastGeneration) podcasts.error = String(reason || "Could not load your podcasts.");
    } finally {
      if (gen === podcastGeneration) podcasts.loading = false;
    }
  }
  $effect(() => { if (mode === "podcasts" && !podcasts.loaded && !podcasts.error) untrack(loadShows); });
  const filteredShows = $derived.by(() => {
    const q = filterQuery.trim().toLocaleLowerCase();
    return q ? podcasts.shows.filter((s) => s.name?.toLocaleLowerCase().includes(q) || s.publisher?.toLocaleLowerCase().includes(q)) : podcasts.shows;
  });

  let railMenu = $state(null), folderMenu = $state(null), createMenu = $state(null);
  let renaming = $state(null), renameDraft = $state(""), renameField = $state(null), deleting = $state(null);
  let merging = $state(null);

  function contextMenuAnchor(event, blocked = false) {
    const keyboard = event.type === "keydown";
    if (keyboard && event.key !== "ContextMenu" && !(event.shiftKey && event.key === "F10")) return null;
    event.preventDefault();
    if (blocked || trackDrag.active || !session.username) return null;
    const trigger = event.currentTarget;
    const bounds = trigger.getBoundingClientRect();
    return { trigger, at: { x: keyboard ? bounds.left + 8 : event.clientX, y: keyboard ? bounds.bottom : event.clientY } };
  }

  function openRailMenu(event, playlist) {
    const hit = contextMenuAnchor(event, railDrag.active);
    if (hit) railMenu = { playlist, ...hit };
  }
  function openFolderMenu(event, entry) {
    const hit = contextMenuAnchor(event, railDrag.active);
    if (hit) folderMenu = { entry, ...hit };
  }

  function folderAction(close, action) {
    const entry = folderMenu?.entry;
    close();
    if (entry) action(entry);
  }
  function startRename(entry) { cancelCreate(); renaming = entry.id; renameDraft = entry.name; }
  function cancelRename() { renaming = null; renameDraft = ""; }
  function commitRename() {
    if (!renaming) return;
    const id = renaming, name = renameDraft;
    cancelRename();
    renameLibraryFolder(id, name);
  }
  $effect(() => { if (renaming && renameField) { renameField.focus(); renameField.select(); } });

  function startFolderInside(entry) {
    cancelRename();
    filtering = false;
    filterQuery = "";
    openFolder(entry.id);
    creating = { kind: "folder", parent: entry.id };
  }

  function deleteMessage(folder) {
    const { playlists, folders } = folderContents(folder);
    const name = `“${folder.name}”`;
    if (!playlists && !folders) return `${name} is removed from your library.`;
    const parts = [
      playlists ? `${playlists} ${playlists === 1 ? "playlist" : "playlists"}` : "",
      folders ? `${folders} ${folders === 1 ? "folder" : "folders"}` : "",
    ].filter(Boolean).join(" and ");
    const ids = new Set(playlistIds(folder));
    const mine = library.filter((row) => ids.has(row.id) && row.owner_id && row.owner_id === session.username).length;
    const yours = !mine ? ""
      : mine === playlists ? (playlists === 1 ? " You made the playlist, so it is deleted." : " You made all of them, so they are deleted.")
      : ` The ${mine} you made ${mine === 1 ? "is" : "are"} deleted.`;
    return `${name} and everything in it are removed from your library: ${parts}.${yours}`;
  }

  function requestDelete(entry) {
    const folder = findFolder(libraryState.tree, entry.id);
    if (folder) deleting = { id: folder.id, message: deleteMessage(folder), busy: false, error: "" };
  }

  async function confirmDelete() {
    const request = deleting;
    if (!request || request.busy) return;
    const inside = new Set(playlistIds(findFolder(libraryState.tree, request.id)));
    request.busy = true;
    request.error = "";
    try {
      await deleteLibraryFolder(request.id);
      openFolder(request.id);
      if (deleting === request) deleting = null;
      if (route.name === "playlist" && inside.has(route.id)) navigate("library");
    } catch (error) {
      if (deleting === request) {
        request.busy = false;
        request.error = error instanceof Error ? error.message : String(error || "Could not delete this folder.");
      }
    }
  }

  function findLastTopLevelKey() {
    for (let i = railEntries.length - 1; i >= 0; i--) {
      const entry = railEntries[i];
      if ((entry.kind === "playlist" || entry.kind === "folder") && !entry.pinned && (entry.parent ?? null) === null) {
        return entry.key;
      }
    }
    return null;
  }

  function resolveRailHit(dragged, item, x, y, lastTarget) {
    const el = document.elementFromPoint(x, y);
    if (!el || !libList?.contains(el)) return undefined;

    let hit;
    if (el.closest(".liked-row")) {
      hit = { kind: "liked" };
    } else {
      const folderBtn = el.closest("[data-folder]");
      const playlistBtn = folderBtn ? null : el.closest("[data-rail-playlist]");
      if (folderBtn) {
        const idx = railIndex.get(`folder:${folderBtn.dataset.folder}`);
        const entry = idx != null ? railEntries[idx] : null;
        if (!entry || entry.kind !== "folder") return undefined;
        const nextEntry = railEntries[idx + 1];
        const firstChildKey = !entry.collapsed && entry.count > 0 && nextEntry?.parent === entry.id ? nextEntry.key : null;
        hit = {
          kind: "folder",
          id: entry.id,
          name: entry.name,
          key: entry.key,
          parent: entry.parent,
          depth: entry.depth,
          collapsed: entry.collapsed,
          count: entry.count,
          firstChildKey,
          rect: folderBtn.getBoundingClientRect(),
        };
      } else if (playlistBtn) {
        const idx = railIndex.get(`playlist:${playlistBtn.dataset.railPlaylist}`);
        const entry = idx != null ? railEntries[idx] : null;
        if (!entry || entry.kind !== "playlist") return undefined;
        hit = {
          kind: "playlist",
          id: entry.playlist.id,
          name: entry.playlist.name,
          key: entry.key,
          parent: entry.parent,
          depth: entry.depth,
          pinned: entry.pinned,
          writable: isWritablePlaylist(entry.playlist),
          rect: playlistBtn.getBoundingClientRect(),
        };
      } else {
        hit = { kind: "empty" };
      }
    }

    const lastTopLevelKey = findLastTopLevelKey();
    const reorderEndOffset = railEntries[railEntries.length - 1]?.kind === "liked"
      ? railOffsets[railEntries.length - 1]
      : railOffsets[railOffsets.length - 1];
    const lastTopLevelBottomY = railBody ? railBody.getBoundingClientRect().top + reorderEndOffset : 0;

    return resolveRailTarget(dragged, y, hit, {
      filtered: !!filterQuery.trim(),
      canMoveIntoFolder: (folderId) => !!moveItem(libraryState.tree, item, folderId),
      isInsideDraggedFolder: (candidateId) => dragged.kind === "folder" && isFolderOrDescendant(libraryState.tree, dragged.id, candidateId),
      isReorderNoop: (targetKey, position, targetParent, targetPinned) =>
        isRailReorderNoop(railEntries, dragged, targetKey, position, targetParent, targetPinned),
      lastTarget,
      lastTopLevelKey,
      lastTopLevelBottomY,
    });
  }

  function dropRailItem(item, target) {
    if (!writable || !target) return;
    if (target.kind === "merge") {
      const source = library.find((p) => p.id === item.id);
      const dest = library.find((p) => p.id === target.playlistId);
      if (source && dest && source.id !== dest.id && libraryKind(source) === "playlist" && isWritablePlaylist(dest)) {
        merging = { source, target: dest };
      }
      return;
    }
    if (target.kind === "folder") {
      const itemKey = `${item.kind}:${item.id}`;
      const wasCustom = pins.order.length > 0;
      moveLibraryItem(item, target.folderId);
      if (wasCustom) {
        if (target.folderId) {
          reorderRailItem(filteredLibrary, itemKey, `folder:${target.folderId}`, "after", target.folderId);
        } else {
          const lastTop = findLastTopLevelKey();
          if (lastTop && lastTop !== itemKey) reorderRailItem(filteredLibrary, itemKey, lastTop, "after", null);
        }
      }
      return;
    }
    if (target.kind === "reorder") {
      if (target.pinned && item.kind === "playlist") {
        const targetId = target.key.startsWith("playlist:") ? target.key.slice(9) : "";
        if (targetId) reorderPins(item.id, targetId, target.position);
        return;
      }
      const itemKey = `${item.kind}:${item.id}`;
      const currentParent = parentOf(libraryState.tree, item);
      reorderRailItem(filteredLibrary, itemKey, target.key, target.position, target.parent);
      if (currentParent !== target.parent) {
        moveLibraryItem(item, target.parent);
      }
    }
  }

  function completeMerge(targetId) {
    merging = null;
    const escaped = typeof CSS?.escape === "function" ? CSS.escape(targetId) : targetId;
    const row = libList?.querySelector?.(`.lib-row[data-pid="${escaped}"]`);
    if (row) pulseRailTarget(row);
  }

  function pressRow(event, item) {
    if (!writable || renaming || event.target.closest?.("input")) return;
    if (item.kind === "folder" && filterQuery.trim()) return;
    const key = `${item.kind}:${item.id}`;
    const pl = item.kind === "playlist" ? library.find((p) => p.id === item.id) : null;
    const dragged = {
      kind: item.kind,
      id: item.id,
      key,
      parent: item.kind === "playlist" && isPinned(item.id) ? null : parentOf(libraryState.tree, item),
      pinned: item.kind === "playlist" && isPinned(item.id),
      canMerge: item.kind === "playlist" && libraryKind(pl) === "playlist",
    };
    pressLibraryItem({
      event,
      rowEl: event.currentTarget,
      item,
      resolve: (x, y, lastTarget) => resolveRailHit(dragged, item, x, y, lastTarget),
      drop: (target) => dropRailItem(item, target),
    });
  }

  const dropRoot = $derived(railDrag.active && railDrag.target?.kind === "folder" && railDrag.target.folderId === null);
  const railInsertLine = $derived.by(() => {
    const t = railDrag.active ? railDrag.target : null;
    if (t?.kind !== "reorder" || !railHeights.row) return null;
    let top;
    if (t.atEnd) {
      top = railEntries[railEntries.length - 1]?.kind === "liked"
        ? railOffsets[railEntries.length - 1]
        : railOffsets[railOffsets.length - 1];
    } else {
      const hoverKey = t.hoverKey ?? t.key;
      const hoverPos = t.hoverPosition ?? t.position;
      const idx = railIndex.get(hoverKey);
      if (idx == null) return null;
      top = hoverPos === "before" ? railOffsets[idx] : railOffsets[idx + 1];
    }
    return { top, left: 8 + (t.depth ?? 0) * 16 };
  });
  $effect(() => {
    session.username; mode; writable;
    untrack(() => { cancelRailDrag(); });
  });
  $effect(() => () => { cancelRailDrag(); });
  $effect(() => {
    session.username;
    untrack(() => { merging = null; });
  });
  $effect(() => {
    session.username; route.name; route.id; mode; filterQuery;
    untrack(() => { railMenu = folderMenu = createMenu = null; });
  });

  const filteredArtists = $derived.by(() => {
    const q = filterQuery.trim().toLocaleLowerCase();
    return q ? followed.artists.filter((a) => a.name?.toLocaleLowerCase().includes(q)) : followed.artists;
  });

  const railEntries = $derived.by(() => {
    if (mode === "artists") return filteredArtists.map((artist) => ({ kind: "artist", key: `artist:${artist.id}`, artist }));
    if (mode === "podcasts") return filteredShows.map((show) => ({ kind: "show", key: `show:${show.id}`, show }));
    const entries = filteredLibrary.map((entry) => ({
      ...entry,
      key: entry.kind === "folder" ? `folder:${entry.id}` : `playlist:${entry.playlist.id}`,
      pinned: entry.kind === "playlist" && isPinned(entry.playlist.id),
    }));
    if (showLiked) {
      const liked = { kind: "liked", key: "liked" };
      if (isPinned("liked")) entries.unshift(liked);
      else entries.push(liked);
    }
    return entries;
  });
  const railIndex = $derived(new Map(railEntries.map((entry, index) => [entry.key, index])));
  const railOffsets = $derived.by(() => {
    const offsets = [0];
    for (const entry of railEntries) {
      const h = entry.kind === "folder" ? railHeights.folder : railHeights.row;
      const editor = entry.kind === "folder" && creating?.parent === entry.id && !entry.collapsed;
      offsets.push(offsets[offsets.length - 1] + h + (editor ? railHeights.create : 0));
    }
    return offsets;
  });
  const renderedRail = $derived.by(() => {
    const extra = [];
    const keep = (key, neighbors = false) => {
      const idx = railIndex.get(key);
      if (idx == null) return;
      extra.push(idx);
      if (neighbors) extra.push(idx - 1, idx + 1);
    };
    keep(focusedKey, true);
    keep(railMenu?.playlist.id === "liked" ? "liked" : `playlist:${railMenu?.playlist.id ?? ""}`);
    keep(`folder:${folderMenu?.entry.id ?? ""}`);
    keep(`folder:${renaming ?? ""}`, true);
    keep(`folder:${creating?.parent ?? ""}`, true);
    keep(railDrag.item ? `${railDrag.item.kind}:${railDrag.item.id}` : "");
    if (railDrag.target?.kind === "reorder") keep(railDrag.target.hoverKey ?? railDrag.target.key, true);
    else if (railDrag.target?.kind === "merge") keep(`playlist:${railDrag.target.playlistId}`);
    else if (railDrag.target?.kind === "folder" && railDrag.target.folderId) keep(`folder:${railDrag.target.folderId}`);
    return collectIndices(railFirst, railLast, railEntries.length, extra).map((index) => ({ entry: railEntries[index], index }));
  });

  function measureRail() {
    if (!libList || !railBody || !railHeights.row) return;
    const above = libList.scrollTop;
    const below = above + libList.clientHeight;
    const at = (offset) => {
      let lo = 0, hi = railEntries.length;
      while (lo < hi) {
        const mid = (lo + hi) >>> 1;
        if (railOffsets[mid + 1] <= offset) lo = mid + 1;
        else hi = mid;
      }
      return lo;
    };
    railFirst = Math.max(0, at(above) - 6);
    railLast = Math.min(railEntries.length, at(below) + 7);
  }

  function retainRailFocus(event) {
    const row = event.target.closest("[data-rail-key]");
    if (row) focusedKey = row.dataset.railKey;
  }
  function releaseRailFocus(event) {
    if (!railBody?.contains(event.relatedTarget)) focusedKey = "";
  }

  $effect(() => {
    if (!rowProbe || !folderProbe || !createProbe) return;
    const measure = () => {
      railHeights.row = rowProbe.getBoundingClientRect().height;
      railHeights.folder = folderProbe.getBoundingClientRect().height;
      railHeights.create = createProbe.getBoundingClientRect().height;
    };
    measure();
    const ro = new ResizeObserver(measure);
    ro.observe(rowProbe);
    ro.observe(folderProbe);
    ro.observe(createProbe);
    return () => ro.disconnect();
  });

  $effect(() => { if (mode === "artists" && !followed.loaded) loadFollowedArtists(); });
  $effect(() => { if (trackDrag.active && trackDrag.canDropPlaylist) mode = "playlists"; });

  let scrolledMode = "playlists", scrolledQuery = "";
  let scheduleFades = () => {};
  $effect(() => {
    const list = libList;
    if (!list) return;
    const update = () => {
      const maxScroll = Math.max(0, list.scrollHeight - list.clientHeight);
      fadeTop = list.scrollTop > 1;
      fadeBottom = list.scrollTop < maxScroll - 1;
      measureRail();
    };
    const handle = watchScrollFrame(list, update);
    scheduleFades = handle.schedule;
    scheduleFades();
    return () => { handle.destroy(); scheduleFades = () => {}; };
  });

  $effect(() => {
    const q = filterQuery, current = mode;
    railOffsets;
    if (!libList) return;
    if (q !== scrolledQuery || current !== scrolledMode) libList.scrollTop = 0;
    scrolledQuery = q;
    scrolledMode = current;
    scheduleFades();
    untrack(measureRail);
  });

  $effect(() => { if (creating && field) field.focus(); });
  $effect(() => {
    if (!filtering) return;
    queueMicrotask(() => filterInput?.focus());
    const onPointerDown = (e) => {
      if (filterQuery.trim() || filterInput?.closest(".field")?.contains(e.target)) return;
      closeFilter();
    };
    document.addEventListener("pointerdown", onPointerDown);
    return () => document.removeEventListener("pointerdown", onPointerDown);
  });

  function openListMenu(event) {
    if (!writable || mode !== "playlists" || event.target.closest(".lib-row, .lib-folder, form, button, input")) return;
    event.preventDefault();
    if (trackDrag.active || railDrag.active || !session.username) return;
    createMenu = { anchor: null, at: { x: event.clientX, y: event.clientY } };
  }
  function startCreate(kind) { filtering = false; filterQuery = ""; cancelRename(); creating = { kind, parent: null }; }
  function showMode(next) { if (mode !== next) { cancelCreate(); mode = next; } }
  function cancelCreate() { creating = null; newName = ""; }
  function startFilter() { cancelCreate(); filtering = true; }
  function closeFilter() { filtering = false; filterQuery = ""; }
  function createFromFilter() { newName = filterQuery.trim(); closeFilter(); creating = { kind: "playlist", parent: null }; commitCreate(); }

  async function commitCreate() {
    if (!creating) return;
    const { kind, parent } = creating;
    const name = newName.trim();
    creating = null;
    newName = "";
    if (!name) return;
    try {
      if (kind === "folder") await createLibraryFolder(name, parent);
      else insertPlaylist(await api.createPlaylist(name));
    } catch (error) {
      ui.error = `Could not create ${kind === "folder" ? `the folder "${name}"` : `"${name}"`}. ${error instanceof Error ? error.message : String(error ?? "")}`.trim();
    }
  }

  const upNextCount = $derived.by(() => {
    const planned = playback.upcoming?.length ?? 0;
    return playback.current_index >= 0 ? planned : Math.max(0, planned - 1);
  });
  const playingId = $derived.by(() => {
    const ctx = playback.queue[playback.current_index]?.context;
    return typeof ctx === "string" ? (/^(?:playlist|album):([^:]+)$/.exec(ctx)?.[1] ?? null) : null;
  });
  const me = $derived(playback.username || session.username || "");
  const updateLabel = $derived(
    updates.phase === "available" ? `Install update ${updates.version} and restart`
    : updates.phase === "installed" ? "Restart to finish updating" : updates.status,
  );
  async function applyUpdate() {
    if (updates.phase === "installed") await restartUpdate(); else await installUpdate();
    if (updates.error) ui.error = updates.error;
  }
  const LIKED = { id: "liked", name: "Liked Songs" };
</script>

{#snippet railSkeleton(count, circle = false)}
  {#each Array.from({ length: count }) as _, i (i)}
    <div class="lib-row" aria-hidden="true">
      <span class="skeleton" style="width:32px;height:32px;border-radius:{circle ? '50%' : 'var(--r1)'}"></span>
      <span class="skeleton line" style="width:{74 - ((i * 13) % 30)}%;height:11px;margin:0"></span>
    </div>
  {/each}
{/snippet}

{#snippet createField(depth)}
  <form class="lib-create" style:padding-left={depth ? `${depth * 16}px` : null} onsubmit={(e) => { e.preventDefault(); commitCreate(); }}>
    <span class="field sm">
      <input
        bind:this={field}
        bind:value={newName}
        aria-label={creating?.kind === "folder" ? "New folder name" : "New playlist name"}
        placeholder={creating?.kind === "folder" ? "Folder name" : "Playlist name"}
        spellcheck="false"
        onblur={commitCreate}
        onkeydown={(e) => e.key === "Escape" && cancelCreate()}
      />
    </span>
  </form>
{/snippet}

<aside class="sidebar glass-chrome" use:frost class:rail-tone-b={railTone.onB}
  style:--rail-tone-a={railTone.a || null} style:--rail-tone-b={railTone.b || null}>
  <div class="sidebar-top" data-tauri-drag-region></div>
  <nav class="nav">
    <button class="nav-item" class:active={route.name === "library"} onclick={() => navigate("library")}>
      <span class="nav-mark"><Icon name="note" size={12} /></span><span>Home</span>
    </button>
    <button
      class="nav-item"
      class:active={route.name === "queue"}
      class:droppable-queue={trackDrag.active}
      data-drop-queue="true"
      onclick={() => navigate("queue")}
    >
      <Icon name="queue" size={17} /><span>Queue</span>
      {#if upNextCount}<span class="nav-count">{upNextCount}</span>{/if}
    </button>
    <button class="nav-item" class:active={route.name === "history"} onclick={() => navigate("history")}>
      <Icon name="clock" size={17} /><span>History</span>
    </button>
  </nav>

  <div class="lib">
    <div class="lib-head">
      {#if filtering}
        <SearchField
          bind:input={filterInput}
          bind:value={filterQuery}
          className="sm lib-filter"
          iconSize={13}
          ariaLabel={FILTER_LABEL[mode][0]}
          placeholder={FILTER_LABEL[mode][1]}
          clearTitle="Clear filter"
          clearLabel="Clear filter"
          alwaysClear
          onClear={closeFilter}
          onkeydown={(e) => e.key === "Escape" && closeFilter()}
        />
      {:else}
        <div class="lib-modes" role="tablist" aria-label="Library collection">
          {#each MODES as [id, label] (id)}
            <button class="lib-mode" class:on={mode === id} role="tab" aria-selected={mode === id} onclick={() => showMode(id)}>{label}</button>
          {/each}
        </div>
        <div class="lib-head-actions">
          <button class="btn-round lib-head-btn" title={FILTER_LABEL[mode][0]} onpointerdown={cancelCreate} onclick={startFilter}>
            <Icon name="search" size={13} />
          </button>
          {#if mode === "playlists" && writable}
            <button
              class="btn-round lib-head-btn lib-new"
              title="Create"
              aria-label="Create playlist or folder"
              aria-haspopup="menu"
              aria-expanded={!!createMenu}
              onpointerdown={cancelCreate}
              onclick={(e) => (createMenu = createMenu ? null : { anchor: e.currentTarget, at: null })}
            >
              <Icon name="plus" size={14} />
            </button>
          {/if}
        </div>
      {/if}
    </div>

    {#if creating && !creating.parent}{@render createField(0)}{/if}

    <div class="lib-list" role="group" aria-label="Your library collection" class:fade-top={fadeTop} class:fade-bottom={fadeBottom} class:droppable={trackDrag.active} class:rail-dragging={railDrag.active} class:drop-root={dropRoot} bind:this={libList} use:scrollbar oncontextmenu={openListMenu}>
      <div class="rail-probes" aria-hidden="true">
        <span class="lib-row" bind:this={rowProbe}></span>
        <span class="lib-folder" bind:this={folderProbe}></span>
        <div class="lib-create" bind:this={createProbe}><span class="field sm"><input tabindex="-1" /></span></div>
      </div>
      <div class="rail-body" bind:this={railBody}
        style:height={railHeights.row ? `${railOffsets[railOffsets.length - 1]}px` : null}
        onfocusin={retainRailFocus} onfocusout={releaseRailFocus}>
        {#each renderedRail as row (row.entry.key)}
          {@const entry = row.entry}
          <div class="rail-item" data-rail-key={entry.key}
            style:position={railHeights.row ? "absolute" : null} style:top={`${railOffsets[row.index]}px`}>
            {#if entry.kind === "artist"}
              <button class="lib-row" class:active={route.name === "artist" && route.id === entry.artist.id} onclick={() => navigateArtist(entry.artist.id, entry.artist.name)}>
                <Cover src={entry.artist.cover_url} id={entry.artist.id} name={entry.artist.name} size={32} circle />
                <span class="lib-name">{entry.artist.name}</span>
              </button>
            {:else if entry.kind === "show"}
              <button class="lib-row lib-show" class:active={route.name === "show" && route.id === entry.show.id} onclick={() => navigate("show", entry.show.id)}>
                <Cover src={entry.show.cover_url} id={entry.show.id} name={entry.show.name} size={32} />
                <span class="lib-two">
                  <span class="lib-name">{entry.show.name}</span>
                  <span class="lib-sub">{entry.show.publisher || "Podcast"}</span>
                </span>
              </button>
            {:else if entry.kind === "liked"}
              <button class="lib-row liked-row" class:active={route.name === "liked"} aria-haspopup="menu"
                onclick={() => navigate("liked")} oncontextmenu={(e) => openRailMenu(e, LIKED)} onkeydown={(e) => openRailMenu(e, LIKED)}>
                <LikedMark size={32} /><span class="lib-name">Liked Songs</span>
                {#if isPinned("liked")}<span class="lib-pin" title="Pinned to top"><Icon name="pin" size={11} /></span>{/if}
              </button>
            {:else if entry.kind === "folder"}
              {#if renaming === entry.id}
                <form class="lib-folder-rename" style:padding-left={`${entry.depth * 16}px`} onsubmit={(e) => { e.preventDefault(); commitRename(); }}>
                  <span class="field sm">
                    <input bind:this={renameField} bind:value={renameDraft} aria-label="Folder name" spellcheck="false" onblur={commitRename} onkeydown={(e) => e.key === "Escape" && cancelRename()} />
                  </span>
                </form>
              {:else}
                {@const folderDropInto = railDrag.active && railDrag.target?.kind === "folder" && railDrag.target.folderId === entry.id}
                <button
                  class="lib-folder"
                  class:shut={entry.collapsed}
                  class:drop-into={folderDropInto}
                  class:drag-source={railDrag.item?.kind === "folder" && railDrag.item.id === entry.id}
                  data-folder={entry.id}
                  style:padding-left={`${8 + entry.depth * 16}px`}
                  aria-expanded={!entry.collapsed}
                  aria-haspopup="menu"
                  title={entry.collapsed ? `Show ${entry.name}` : `Hide ${entry.name}`}
                  onclick={() => toggleFolder(entry.id)}
                  onpointerdown={(e) => pressRow(e, { kind: "folder", id: entry.id })}
                  oncontextmenu={(e) => openFolderMenu(e, entry)}
                  onkeydown={(e) => openFolderMenu(e, entry)}
                >
                  <span class="lib-chevron"><Icon name="chevron-down" size={12} /></span>
                  <span class="lib-folder-name">{entry.name}</span>
                  {#if folderDropInto}
                    <span class="lib-folder-badge" aria-hidden="true">Move in</span>
                  {:else if entry.collapsed && entry.count}
                    <span class="lib-count">{entry.count}</span>
                  {/if}
                </button>
              {/if}
              {#if creating?.parent === entry.id && !entry.collapsed}{@render createField(entry.depth + 1)}{/if}
            {:else}
              <PlaylistRailRow playlist={entry.playlist} depth={entry.depth} parent={entry.parent} {observeCover}
                pinned={isPinned(entry.playlist.id)}
                active={route.name === libraryKind(entry.playlist) && route.id === entry.playlist.id}
                playing={playingId === entry.playlist.id}
                onmenu={openRailMenu}
                onpress={(e, playlist) => pressRow(e, { kind: "playlist", id: playlist.id })} />
            {/if}
          </div>
        {/each}

        {#if railInsertLine}
          <div class="rail-insert" style:top="{railInsertLine.top}px" style:left="{railInsertLine.left}px" aria-hidden="true"></div>
        {/if}

        <div style:padding-top={`${railOffsets[railOffsets.length - 1]}px`}>
          {#if mode === "artists"}
            {#if followed.loading && !followed.artists.length}{@render railSkeleton(6, true)}
            {:else if followed.error}<p class="lib-filter-empty">Your artists couldn't load. <button class="link-more" onclick={() => loadFollowedArtists({ force: true })}>Try again</button></p>
            {:else if filterQuery.trim() && !filteredArtists.length}<p class="lib-filter-empty">No matching artists</p>
            {:else if followed.loaded && !followed.artists.length}<p class="lib-filter-empty">You are not following any artists yet</p>{/if}
          {:else if mode === "podcasts"}
            {#if podcasts.loading && !podcasts.shows.length}{@render railSkeleton(6)}
            {:else if podcasts.error}<p class="lib-filter-empty">Your podcasts couldn't load. <button class="link-more" onclick={loadShows}>Try again</button></p>
            {:else if filterQuery.trim() && !filteredShows.length}<p class="lib-filter-empty">No matching podcasts</p>
            {:else if podcasts.loaded && !podcasts.shows.length}<p class="lib-filter-empty">No saved podcasts yet</p>{/if}
          {:else}
            {#if !libraryState.loaded && !library.length}{@render railSkeleton(8)}
            {:else if filterQuery.trim() && !filteredLibrary.length && !showLiked}
              <p class="lib-filter-empty">No matching playlists {#if writable}<button class="link-more" onclick={createFromFilter}>Create “{filterQuery.trim()}”</button>{/if}</p>
            {:else if libraryState.loaded && !library.length}<p class="lib-filter-empty">No playlists in your library yet</p>{/if}
          {/if}
        </div>
      </div>
    </div>
  </div>

  <div class="account">
    <button class="nav-item account-me" class:active={route.name === "profile" && (!route.id || route.id === me)} title="Your profile" disabled={!me} onclick={() => navigate("profile", me)}>
      <Cover src={avatar.url} id={me || "account"} name={me || "?"} size={20} circle />
      <span>{me || "Not signed in"}</span>
    </button>
    <button class="btn-round account-gear" class:on={route.name === "settings"} title="Settings" aria-label="Settings" onclick={() => navigate("settings")}>
      <Icon name="settings" size={17} />
    </button>
    {#if updates.version}
      <button class="btn-round on" title={updateLabel} aria-label={updateLabel} disabled={updates.busy} onclick={applyUpdate}>
        <Icon name="download" size={17} />
      </button>
    {/if}
  </div>
  <GlassRim />
</aside>

{#if railMenu}
  <Menu at={railMenu.at} returnTo={railMenu.trigger} group label={`${railMenu.playlist.name} actions`} onclose={() => (railMenu = null)}>
    {#snippet children(close)}<PlaylistActions playlist={railMenu.playlist} {close} />{/snippet}
  </Menu>
{/if}

{#if createMenu}
  <Menu anchor={createMenu.anchor} at={createMenu.at} label="Create" onclose={() => (createMenu = null)}>
    {#snippet children(close)}
      <button class="menu-item" role="menuitem" onclick={() => { close(); startCreate("playlist"); }}><Icon name="playlist-add" size={16} />Create playlist</button>
      <button class="menu-item" role="menuitem" onclick={() => { close(); startCreate("folder"); }}><Icon name="folder-plus" size={16} />Create folder</button>
      {#if pins.order.length > 0}
        <div class="menu-sep" role="separator"></div>
        <button class="menu-item" role="menuitem" onclick={() => { close(); resetCustomOrder(); }}><Icon name="restore" size={16} />Reset to recent order</button>
      {/if}
    {/snippet}
  </Menu>
{/if}

{#if folderMenu}
  <Menu at={folderMenu.at} returnTo={folderMenu.trigger} group label={`${folderMenu.entry.name} actions`} onclose={() => (folderMenu = null)}>
    {#snippet children(close)}
      <button class="menu-item" role="menuitem" onclick={() => folderAction(close, startRename)}><Icon name="pencil" size={16} />Rename</button>
      <button class="menu-item" role="menuitem" onclick={() => folderAction(close, startFolderInside)}><Icon name="folder-plus" size={16} />Create folder</button>
      <MoveToFolder item={{ kind: "folder", id: folderMenu.entry.id }} {close} />
      <div class="menu-sep" role="separator"></div>
      <button class="menu-item danger" role="menuitem" onclick={() => folderAction(close, requestDelete)}><Icon name="trash" size={16} />Delete folder…</button>
    {/snippet}
  </Menu>
{/if}

{#if deleting}
  <ConfirmDialog
    open
    title="Delete this folder?"
    message={deleting.message}
    confirmLabel="Delete folder"
    busyLabel="Deleting…"
    busy={deleting.busy}
    error={deleting.error}
    onConfirm={confirmDelete}
    onCancel={() => (deleting = null)}
  />
{/if}

{#if merging}
  <PlaylistMergeDialog
    source={merging.source}
    target={merging.target}
    onComplete={completeMerge}
    onCancel={() => (merging = null)}
  />
{/if}

<style>
  .rail-body { position: relative; overflow-anchor: none; }
  .rail-item { left: 0; right: 0; }
  .rail-probes { position: absolute; visibility: hidden; pointer-events: none; width: 1px; overflow: hidden; }
  .lib-row.liked-row { grid-template-columns: 32px minmax(0, 1fr) auto; }
  .lib-head-btn { width: 22px; height: 22px; }
  @media (max-width: 1180px) { .lib-new { display: none; } }
  :global(.field.lib-filter) { width: 100%; }
  .lib-folder {
    display: flex; align-items: center; gap: var(--s2); width: 100%; height: 30px; min-width: 0; padding-right: var(--s2);
    border-radius: var(--r2); text-align: left; color: var(--fg-2); font-size: var(--t-12);
    transition: color var(--d1) var(--ease), background-color var(--d1) var(--ease);
  }
  .lib-folder:hover { color: var(--fg); background: var(--hover); }
  .lib-chevron { display: grid; place-items: center; width: 16px; flex: none; color: var(--fg-3); transition: transform var(--d2) var(--ease); }
  .lib-folder:hover .lib-chevron { color: var(--fg-2); }
  .lib-folder.shut .lib-chevron { transform: rotate(-90deg); }
  .lib-folder-name { min-width: 0; flex: 1; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
  .lib-folder .lib-count { flex: none; }
  .lib-folder.drop-into {
    color: var(--fg);
    background: linear-gradient(180deg, rgba(255, 255, 255, 0.12), rgba(255, 255, 255, 0.05));
    box-shadow:
      inset 0 0 0 1px rgba(255, 255, 255, 0.22),
      inset 0 1px 0 rgba(255, 255, 255, 0.26);
  }
  .lib-folder.drop-into .lib-chevron { color: var(--fg); }
  .lib-folder-badge {
    flex: none;
    display: inline-flex; align-items: center; justify-content: center;
    height: 19px; padding: 0 8px; border-radius: var(--rf);
    background: linear-gradient(180deg, rgba(255, 255, 255, 0.16), rgba(255, 255, 255, 0.07));
    box-shadow:
      inset 0 0 0 1px rgba(255, 255, 255, 0.24),
      inset 0 1px 0 rgba(255, 255, 255, 0.30),
      0 2px 6px -2px rgba(0, 0, 0, 0.4);
    color: var(--fg);
    font-family: var(--font-small); font-size: 10px; font-weight: var(--w-semi);
    letter-spacing: 0.01em; white-space: nowrap;
  }
  .lib-folder.drag-source { opacity: 0.4; }
  .lib-list.rail-dragging .lib-folder:hover:not(.drop-into) { color: var(--fg-2); background: transparent; }
  .lib-list.drop-root { box-shadow: inset 0 0 0 1px rgba(255, 255, 255, 0.20); border-radius: var(--r2); }
  .rail-insert {
    position: absolute; right: 6px; height: 2px; margin-top: -1px;
    border-radius: var(--rf);
    background: var(--accent);
    box-shadow: 0 0 10px color-mix(in srgb, var(--accent) 68%, transparent);
    pointer-events: none; z-index: 8;
  }
  .rail-insert::before {
    content: ""; position: absolute; left: -3px; top: 50%;
    width: 6px; height: 6px; margin-top: -3px; border-radius: 50%;
    background: color-mix(in srgb, var(--accent) 84%, #ffffff);
    box-shadow: 0 0 8px color-mix(in srgb, var(--accent) 78%, transparent);
  }
  .lib-folder-rename { display: flex; align-items: center; height: 30px; }
  .lib-folder-rename .field { width: 100%; }
  .lib-pin { display: grid; place-items: center; color: var(--fg-3); }
  .lib-show { grid-template-columns: 32px minmax(0, 1fr); }
  .lib-two { display: flex; flex-direction: column; min-width: 0; gap: 1px; }
  .lib-sub { font-family: var(--font-small); font-size: var(--t-11); color: var(--fg-3); overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
  .account { display: flex; align-items: center; gap: var(--s1); }
  .account-me { flex: 1; min-width: 0; }
  .account-me:disabled { opacity: 1; cursor: default; }
  .account-me :global(.art) { flex: none; }
  .account-gear { color: var(--fg-2); }
</style>
