<script>
  import Icon from "../components/Icon.svelte";

  let { title, id, count, note, onSeeAll, children } = $props();
</script>

<div class="section-head">
  <h2 class="section-title" {id}>{title}{#if count != null}<span class="section-count tnum">{count}</span>{/if}{#if note} <span class="section-note">{note}</span>{/if}</h2>
  {#if onSeeAll}
    <button class="link-more" onclick={onSeeAll}>See all<Icon name="fwd" size={12} /></button>
  {/if}
  {@render children?.()}
</div>
