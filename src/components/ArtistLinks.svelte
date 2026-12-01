<script>
  import { navigate, navigateArtist } from "../lib/state.svelte.js";

  /**
   * Navigable artist credits (or podcast show link when `track` is an episode).
   * Rendered as inline spans so parent `text-overflow: ellipsis` truncates cleanly.
   */
  let { track = null, names = [], ids = [], id = "", class: cls = "" } = $props();

  const isEpisode = $derived(!!track?.uri?.startsWith("spotify:episode:"));
  const episodeLabel = $derived(track?.album_name || track?.artist_names?.[0] || "");
  const effectiveNames = $derived(track ? (track.artist_names ?? []) : names);
  const effectiveIds = $derived(track ? (track.artist_ids ?? []) : ids);
  const effectiveId = $derived(track ? (track.artist_id ?? "") : id);

  const linkIds = $derived(
    effectiveNames.map((_, i) => (effectiveIds.length ? (effectiveIds[i] ?? "") : i === 0 ? effectiveId : "")),
  );

  function activate(event, action) {
    if (event.type === "keydown" && event.key !== "Enter" && event.key !== " ") return;
    event.preventDefault();
    event.stopPropagation();
    action();
  }
</script>

<span class={cls}>
  {#if isEpisode}
    {#if track.album_id}
      <span
        class="artist-link"
        role="link"
        tabindex="0"
        title="Go to {episodeLabel}"
        onclick={(e) => activate(e, () => navigate("show", track.album_id))}
        onkeydown={(e) => activate(e, () => navigate("show", track.album_id))}
      >{episodeLabel}</span>
    {:else}
      <span>{episodeLabel}</span>
    {/if}
  {:else}
    {#each effectiveNames as name, i}
      {#if i > 0}<span class="sep">, </span>{/if}
      {#if linkIds[i]}
        <span
          class="artist-link"
          role="link"
          tabindex="0"
          title="Go to {name}"
          onclick={(e) => activate(e, () => navigateArtist(linkIds[i], name))}
          onkeydown={(e) => activate(e, () => navigateArtist(linkIds[i], name))}
        >{name}</span>
      {:else}
        <span>{name}</span>
      {/if}
    {/each}
  {/if}
</span>

<style>
  .artist-link {
    cursor: pointer;
    transition: color var(--d1) var(--ease);
  }
  .artist-link:hover {
    color: var(--fg);
    text-decoration: underline;
  }
  .sep {
    white-space: pre;
  }
</style>
