<script module>
  // Remember decoded resolved URLs across mounts so virtualized scroll-back and
  // shelf transitions paint at full opacity immediately without a pending flash.
  const DECODED_MAX = 512;
  const decodedUrls = new Set();
  function rememberDecoded(resolved) {
    if (!resolved) return;
    if (decodedUrls.has(resolved)) return;
    if (decodedUrls.size >= DECODED_MAX) {
      const oldest = decodedUrls.values().next().value;
      if (oldest !== undefined) decodedUrls.delete(oldest);
    }
    decodedUrls.add(resolved);
  }
</script>

<script>
  import { untrack } from "svelte";
  import { coverUrl, isCoverProtocolUrl } from "../lib/state.svelte.js";
  import { identityTone } from "../lib/covertone.svelte.js";

  // Artwork tiers: own cover -> 2x2 mosaic -> single fallback cover -> generated identity tile.
  let {
    src = "",
    srcs = [],
    id = "",
    name = "",
    size = 48,
    fill = false,
    natural = false,
    lg = false,
    circle = false,
    raised = false,
    class: cls = "",
  } = $props();

  const pool = $derived([...new Set(srcs.filter(Boolean))].slice(0, 4));
  const tier = $derived(src ? "single" : pool.length >= 4 ? "mosaic" : pool.length ? "single" : "gen");
  const primary = $derived(src || pool[0] || "");
  const letter = $derived((name.trim()[0] ?? "?").toUpperCase());
  const seedTone = $derived(identityTone(id || name));
  let failed = $state({});
  let shown = $state({});

  const activeUrls = $derived(tier === "mosaic" ? pool : primary ? [primary] : []);
  $effect.pre(() => {
    const keep = new Set(activeUrls);
    untrack(() => {
      for (const key of Object.keys(shown)) {
        if (!keep.has(key)) delete shown[key];
      }
      for (const key of Object.keys(failed)) {
        if (!keep.has(key)) delete failed[key];
      }
    });
  });

  const isShown = (raw, resolved) => !!shown[raw] || (!!resolved && decodedUrls.has(resolved));
  const revealed = $derived(
    tier === "mosaic"
      ? pool.every((u) => isShown(u, coverUrl(u, mosaicCellSize)))
      : isShown(primary, primarySrc),
  );
  const lost = $derived(
    tier === "mosaic" ? pool.some((u) => failed[u]) : !!failed[primary],
  );

  // Use anonymous CORS for cover-protocol/same-origin URLs to share Blink's MemoryCache with covertone and Ambient.
  function imageCrossOrigin(resolved) {
    if (!resolved) return undefined;
    if (isCoverProtocolUrl(resolved)) return "anonymous";
    try {
      if (typeof location !== "undefined" && new URL(resolved, location.href).origin === location.origin) {
        return "anonymous";
      }
    } catch {
      // Unparseable URL: omit crossorigin rather than breaking the image load.
    }
    return undefined;
  }

  const singleSize = $derived(fill || natural ? 0 : size);
  const mosaicCellSize = $derived(fill || natural ? 0 : Math.round(size / 2));
  const primarySrc = $derived(primary ? coverUrl(primary, singleSize) : "");

  function bindArt(node, url) {
    let gate = null;
    const mark = (u) => {
      rememberDecoded(node.getAttribute("src") || node.currentSrc);
      shown[u] = true;
    };
    const arm = (u) => {
      gate?.abort();
      gate = new AbortController();
      if (node.complete && node.naturalWidth > 0) {
        mark(u);
        return;
      }
      node.addEventListener("load", () => mark(u), { once: true, signal: gate.signal });
      node.addEventListener("error", () => (failed[u] = true), { once: true, signal: gate.signal });
    };
    arm(url);
    return {
      update: arm,
      destroy: () => gate?.abort(),
    };
  }
</script>

{#if tier !== "gen" && !lost}
  <span
    class="art {cls}"
    class:lg
    class:circle
    class:raised
    class:mosaic={tier === "mosaic"}
    class:natural
    class:pending={!revealed}
    class:ready={revealed}
    style:width={fill || natural ? "100%" : `${size}px`}
    style:height={natural ? null : fill ? "100%" : `${size}px`}
  >
    {#if tier === "mosaic"}
      {#each pool as url (url)}
        {@const cellSrc = coverUrl(url, mosaicCellSize)}
        <img use:bindArt={url} class:fresh={!isShown(url, cellSrc)} src={cellSrc} crossorigin={imageCrossOrigin(cellSrc)} alt="" width={Math.round(size / 2)} height={Math.round(size / 2)} draggable="false" loading="lazy" decoding="async" />
      {/each}
    {:else}
      <img use:bindArt={primary} class:fresh={!isShown(primary, primarySrc)} src={primarySrc} crossorigin={imageCrossOrigin(primarySrc)} alt={name} width={size} height={size} draggable="false" loading="lazy" decoding="async" />
    {/if}
  </span>
{:else}
  <span
    class="art gen {cls}"
    class:lg
    class:circle
    class:raised
    style:width={fill ? "100%" : `${size}px`}
    style:height={fill ? "100%" : `${size}px`}
    style:--tone-a={seedTone.tileA}
    style:--tone-b={seedTone.tileB}
    style:--tile={fill ? null : `${size}px`}
    data-letter={letter}
    role="img"
    aria-label={name}
  ></span>
{/if}
