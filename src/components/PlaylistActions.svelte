<script module>
  // Cross-view handoff for rail-initiated playlist actions (rename, cleanup, delete).
  export const playlistRequest = $state({ id: null, action: null });
</script>

<script>
  import { addToLibrary, library, libraryKind, navigate, presentation, removeFromLibrary, session } from "../lib/state.svelte.js";
  import { isPinned, togglePin } from "../lib/pins.svelte.js";
  import { spotifyLink } from "../lib/spotify-link.js";
  import CopyLinkItem from "./CopyLinkItem.svelte";
  import Icon from "./Icon.svelte";
  import MoveToFolder from "./MoveToFolder.svelte";

  // Shared playlist menu used by PlaylistView's header "…" and Sidebar's context menu.
  let { playlist, trackCount = null, close, onRename = null, onCleanup = null, onDelete = null } = $props();

  const id = $derived(playlist?.id ?? "");
  const count = $derived(trackCount ?? playlist?.tracks_total ?? 0);
  const liked = $derived(id === "liked");
  const writable = $derived(!presentation.name);
  const editable = $derived(writable && !liked && !!playlist?.owner_id && playlist.owner_id === session.username);
  const inLibrary = $derived(writable && !liked && library.some((entry) => entry.id === id));
  const pinnable = $derived(liked || inLibrary);

  // Capture props before closing: closing the rail context menu clears its target state.
  function pin() {
    togglePin(id);
    close?.(true);
  }

  function run(action, local) {
    const target = id;
    close?.();
    if (local) {
      local();
      return;
    }
    playlistRequest.id = target;
    playlistRequest.action = action;
    navigate("playlist", target);
  }

  function remove() {
    const target = id;
    close?.();
    removeFromLibrary(target);
  }

  function add() {
    const row = playlist;
    close?.(true);
    addToLibrary(row);
  }
</script>

{#if writable && !liked && !inLibrary && id}
  <button class="menu-item" role="menuitem" onclick={add}><Icon name="library-add" size={16} />Add to Your Library</button>
{/if}
{#if pinnable}
  <button class="menu-item" role="menuitem" onclick={pin}><Icon name="pin-line" size={16} />{isPinned(id) ? "Unpin" : "Pin to top"}</button>
{/if}
{#if inLibrary}
  <MoveToFolder item={{ kind: "playlist", id }} {close} />
{/if}
{#if editable}
  <button class="menu-item" role="menuitem" onclick={() => run("rename", onRename)}><Icon name="pencil" size={16} />Rename…</button>
  <button class="menu-item" role="menuitem" disabled={!count} onclick={() => run("cleanup", onCleanup)}><Icon name="filter" size={16} />Remove songs by rules…</button>
{/if}
{#if !liked}
  <CopyLinkItem link={spotifyLink(libraryKind(playlist), id)} {close} />
{/if}
{#if editable}
  <div class="menu-sep" role="separator"></div>
  <button class="menu-item danger" role="menuitem" onclick={() => run("delete", onDelete)}><Icon name="trash" size={16} />Delete playlist…</button>
{:else if inLibrary}
  <div class="menu-sep" role="separator"></div>
  <button class="menu-item" role="menuitem" onclick={remove}><Icon name="library-remove" size={16} />Remove from Your Library</button>
{/if}
