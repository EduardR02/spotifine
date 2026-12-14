<script>
  import { getContext, untrack } from "svelte";
  import { libraryState, moveLibraryItem } from "../lib/state.svelte.js";
  import { folderTargets, parentOf } from "../lib/library-tree.js";
  import { scrollbar } from "../lib/scrollbar.js";
  import { createSubmenuHover } from "../lib/submenu-hover.js";
  import Icon from "./Icon.svelte";
  import Menu, { SUBMENU_HOST, focusFirstMenuItem, placeSubmenuPopover } from "./Menu.svelte";

  /** "Move to folder" menu item + submenu for a playlist or folder. */
  let { item, close } = $props();

  const SUBMENU_ID = "move-to-folder";
  const host = getContext(SUBMENU_HOST);
  const fallback = host ? null : createSubmenuHover({
    onOpen: (_id, { focus }) => openSubmenu(focus),
    onClose: () => { placement = null; },
    onFocus: () => focusFirstMenuItem(submenuEl),
    getSubmenuRect: () => submenuEl?.getBoundingClientRect() ?? null,
  });
  const submenus = host ?? fallback;

  let button = $state(null);
  let submenuEl = $state(null);
  let placement = $state(null);
  let autofocus = $state(false);

  const targets = $derived(folderTargets(libraryState.tree, item));
  const inside = $derived(parentOf(libraryState.tree, item) !== null);

  function openSubmenu(focus = false) {
    if (!button || (!targets.length && !inside)) return false;
    autofocus = focus;
    const wanted = (targets.length + (inside ? 1 : 0)) * 32 + 16;
    placement = placeSubmenuPopover(button, wanted, { width: 220, preferLeft: false, minH: 0 });
    return true;
  }

  $effect(() => {
    if (!host) return () => fallback?.destroy();
    return host.register(SUBMENU_ID, {
      open: ({ focus }) => openSubmenu(focus),
      close: () => { placement = null; },
      focus: () => focusFirstMenuItem(submenuEl),
      getRect: () => submenuEl?.getBoundingClientRect() ?? null,
    });
  });

  // Close if the target item changes while the host menu remains open.
  let itemKey = "";
  $effect(() => {
    const nextKey = `${item?.kind ?? ""}:${item?.id ?? ""}`;
    if (itemKey && itemKey !== nextKey && untrack(() => placement)) {
      placement = null;
      submenus.notifyClosed(SUBMENU_ID);
    }
    itemKey = nextKey;
  });

  function choose(folder) {
    // Capture before closing the host menu drops what `item` derives from.
    const moving = { kind: item.kind, id: item.id };
    placement = null;
    submenus.reset();
    close?.();
    moveLibraryItem(moving, folder);
  }
</script>

{#if targets.length || inside}
  <button
    class="menu-item"
    role="menuitem"
    bind:this={button}
    aria-haspopup="menu"
    aria-expanded={!!placement}
    onpointerenter={(e) => submenus.enterTrigger(SUBMENU_ID, e, button)}
    onpointerleave={(e) => submenus.leaveTrigger(SUBMENU_ID, e)}
    onclick={() => submenus.openClick(SUBMENU_ID, button)}
    onkeydown={(e) => submenus.onTriggerKeyDown(SUBMENU_ID, e, button)}
  >
    <Icon name="folder-move" size={16} /><span class="menu-label">Move to folder</span>
    <span class="chev"><Icon name="forward" size={14} /></span>
  </button>
{/if}
{#if placement}
  <Menu
    class="submenu folder-submenu"
    {placement}
    group
    submenu
    {autofocus}
    bind:element={submenuEl}
    returnTo={button}
    label="Move to folder"
    onpointerenter={(e) => submenus.enterSubmenu(SUBMENU_ID, e)}
    onpointerleave={(e) => submenus.leaveSubmenu(SUBMENU_ID, e)}
    onclose={() => {
      placement = null;
      submenus.notifyClosed(SUBMENU_ID);
    }}
  >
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
