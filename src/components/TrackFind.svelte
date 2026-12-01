<script>
  import Icon from "./Icon.svelte";
  import SearchField from "./SearchField.svelte";

  let { query = $bindable(""), label = "Find in this playlist", status = "", disabled = false } = $props();

  let open = $state(false);
  let input = $state(null);
  $effect(() => { if (open) input?.focus(); });

  function close() {
    query = "";
    open = false;
  }
</script>

{#if open}
  <SearchField
    bind:value={query}
    bind:input
    className="track-find"
    placeholder={label}
    ariaLabel={label}
    clearLabel="Clear and close"
    alwaysClear
    onClear={close}
    onkeydown={(e) => { if (e.key === "Escape") { e.preventDefault(); e.stopPropagation(); close(); } }}
    onblur={() => { if (!query.trim()) close(); }}
  >
    {#snippet trailing()}
      {#if status}<span class="track-find-status" role="status">{status}</span>{/if}
    {/snippet}
  </SearchField>
{:else}
  <button class="btn-round lg" title={label} aria-label={label} {disabled} onclick={() => (open = true)}>
    <Icon name="search" size={19} />
  </button>
{/if}

<style>
  :global(.field.track-find) { flex: 1 1 0; min-width: 150px; max-width: 280px; margin-left: var(--s1); }
  .track-find-status {
    flex: none; color: var(--fg-3); white-space: nowrap;
    font-family: var(--font-number); font-size: var(--t-11); font-weight: var(--w-med);
    font-variant-numeric: tabular-nums;
  }
</style>
