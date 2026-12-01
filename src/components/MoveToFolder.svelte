<script>
  import { libraryState, moveLibraryItem } from "../lib/state.svelte.js";
  import { folderTargets, parentOf } from "../lib/library-tree.js";
  import { scrollbar } from "../lib/scrollbar.js";
  import Icon from "./Icon.svelte";
  import Menu, { placeSubmenuPopover } from "./Menu.svelte";

  /** "Move to folder" menu item + submenu for a playlist or folder. */
  let { item, close } = $props();

  let button = $state(null);
  let placement = $state(null);

  const targets = $derived(folderTargets(libraryState.tree, item));
  const inside = $derived(parentOf(libraryState.tree, item) !== null);

  function show() {
    if (placement) {
      placement = null;
      return;
    }
    const wanted = (targets.length + (inside ? 1 : 0)) * 32 + 16;
    placement = placeSubmenuPopover(button, wanted, { width: 220, preferLeft: false, minH: 0 });
  }

  function choose(folder) {
    // Capture before closing the host menu drops what `item` derives from.
    const moving = { kind: item.kind, id: item.id };
    placement = null;
    close?.();
    moveLibraryItem(moving, folder);
  }
</script>

{#if targets.length || inside}
  <button class="menu-item" bind:this={button} aria-haspopup="menu" aria-expanded={!!placement} onclick={show}>
    <Icon name="folder-move" size={16} /><span class="menu-label">Move to folder</span>
    <span class="chev"><Icon name="forward" size={14} /></span>
  </button>
{/if}
{#if placement}
  <Menu class="submenu folder-submenu" {placement} group returnTo={button} label="Move to folder" onclose={() => (placement = null)}>
    <div class="folder-scroll" use:scrollbar style:max-height="{placement.maxH}px">
      {#if inside}
        <button class="menu-item" onclick={() => choose(null)}><span class="menu-label">Remove from folders</span></button>
        {#if targets.length}<div class="menu-sep" role="separator"></div>{/if}
      {/if}
      {#each targets as target (target.id)}
        <button class="menu-item" title={target.name} style:padding-left="calc(var(--s3) + {target.depth * 14}px)" onclick={() => choose(target.id)}>
          <span class="menu-label">{target.name}</span>
        </button>
      {/each}
    </div>
  </Menu>
{/if}

<style>
  :global(.menu.folder-submenu) { padding: 0; }
  .folder-scroll { padding: var(--s1); overflow-y: auto; overscroll-behavior: contain; }
  .menu-label { min-width: 0; overflow: hidden; text-overflow: ellipsis; }
</style>
