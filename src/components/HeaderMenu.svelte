<script>
  import { untrack } from "svelte";
  import { route } from "../lib/state.svelte.js";
  import Icon from "./Icon.svelte";
  import Menu from "./Menu.svelte";

  let { label, children } = $props();

  let open = $state(false);
  let button = $state(null);

  $effect(() => {
    route.name;
    route.id;
    untrack(() => (open = false));
  });
</script>

<button
  class="btn-round lg"
  bind:this={button}
  title={label}
  aria-label={label}
  aria-haspopup="menu"
  aria-expanded={open}
  onclick={() => (open = !open)}
>
  <Icon name="more" size={20} />
</button>
{#if open}
  <!-- A group menu: an item may hang a submenu off it (Move to folder). -->
  <Menu anchor={button} {label} group onclose={() => (open = false)} {children} />
{/if}
