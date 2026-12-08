<script module>
  /** Observe whether a line-clamped text block overflows (or is currently expanded). */
  export function observeLineClamp(el, isExpanded, onChange) {
    if (!el) return;
    const measure = () => {
      if (el.isConnected) onChange(isExpanded() || el.scrollHeight - el.clientHeight > 2);
    };
    measure();
    const observer = new ResizeObserver(measure);
    observer.observe(el);
    return () => observer.disconnect();
  }
</script>

<script>
  import { openUrl } from "@tauri-apps/plugin-opener";
  import { navigate } from "../lib/state.svelte.js";
  import { parseBiography } from "../lib/bio.js";

  let { source = "", lines = 4 } = $props();

  const nodes = $derived(parseBiography(source));
  let expanded = $state(false);
  $effect.pre(() => { source; expanded = false; });

  let body = $state(null);
  let clipped = $state(false);
  $effect(() => {
    nodes; lines;
    return observeLineClamp(body, () => expanded, (v) => (clipped = v));
  });

  const openExternal = (href) => openUrl(href).catch(() => {});
</script>

{#snippet content(list)}
  {#each list as node, i (i)}
    {#if node.kind === "text"}{node.value}
    {:else if node.kind === "break"}<br />
    {:else if node.kind === "paragraph"}
      <span class="bio-p">{@render content(node.children)}</span>
    {:else if node.kind === "emphasis"}
      {#if node.strong}<strong>{@render content(node.children)}</strong>
      {:else}<em>{@render content(node.children)}</em>{/if}
    {:else if node.kind === "route"}
      <span
        class="bio-link"
        role="link"
        tabindex="0"
        onclick={() => navigate(node.route, node.id)}
        onkeydown={(e) => (e.key === "Enter" || e.key === " ") && (e.preventDefault(), navigate(node.route, node.id))}
      >{@render content(node.children)}</span>
    {:else if node.kind === "external"}
      <span
        class="bio-link out"
        role="link"
        tabindex="0"
        title={node.href}
        onclick={() => openExternal(node.href)}
        onkeydown={(e) => (e.key === "Enter" || e.key === " ") && (e.preventDefault(), openExternal(node.href))}
      >{@render content(node.children)}</span>
    {/if}
  {/each}
{/snippet}

{#if nodes.length}
  <div class="bio">
    <p class="bio-body" class:clamped={!expanded} style:--bio-lines={lines} bind:this={body}>
      {@render content(nodes)}
    </p>
    {#if clipped}
      <button class="bio-toggle" aria-expanded={expanded} onclick={() => (expanded = !expanded)}>
        {expanded ? "Show less" : "Read more"}
      </button>
    {/if}
  </div>
{/if}

<style>
  .bio-body { max-width: 68ch; color: var(--fg-1); font-size: var(--t-13); line-height: 1.62; }
  .bio-body.clamped { display: -webkit-box; -webkit-box-orient: vertical; -webkit-line-clamp: var(--bio-lines, 4); overflow: hidden; }
  .bio-p { display: block; }
  .bio-p + .bio-p { margin-top: var(--s3); }
  .bio-body :global(strong) { font-weight: var(--w-med); color: var(--fg); }
  .bio-link {
    border-radius: var(--r1); color: var(--fg); cursor: pointer; text-decoration: underline;
    text-decoration-color: color-mix(in srgb, var(--foam) 42%, transparent);
    text-decoration-thickness: 1px; text-underline-offset: 2px;
    transition: color var(--d1) var(--ease), text-decoration-color var(--d1) var(--ease);
  }
  .bio-link:hover, :global(:root[data-kbd-nav]) .bio-link:focus-visible { color: var(--accent); text-decoration-color: var(--accent); }
  .bio-toggle { display: inline-block; margin-top: var(--s2); color: var(--fg-2); font-size: var(--t-12); transition: color var(--d1) var(--ease); }
  .bio-toggle:hover { color: var(--accent); }
</style>
