<script>
  import { openUrl } from "@tauri-apps/plugin-opener";
  import { credits, closeCredits } from "../lib/state.svelte.js";
  import { coverTone } from "../lib/covertone.svelte.js";
  import Icon from "./Icon.svelte";
  import Cover from "./Cover.svelte";
  import SearchField from "./SearchField.svelte";
  import { modalDialog } from "./modal-dialog.js";
  import { scrollbar } from "../lib/scrollbar.js";

  let query = $state("");
  const titleId = "credits-dialog-title";
  const FILTERABLE_FROM = 12;
  // Delay opening briefly while loading so fast replies pick compact vs wide before first paint.
  const WIDTH_GRACE_MS = 140;

  let compact = $state(false);
  let readyToShow = $state(false);

  const contributorCount = (data) =>
    (data?.groups ?? []).reduce((sum, g) => sum + (g.contributors?.length ?? 0), 0);

  $effect(() => {
    if (!credits.open) { readyToShow = false; return; }
    if (readyToShow) return;
    let timer = 0;
    const show = () => {
      query = "";
      compact = !credits.loading && contributorCount(credits.data) < FILTERABLE_FROM;
      readyToShow = true;
    };
    if (credits.loading) timer = setTimeout(show, WIDTH_GRACE_MS);
    else show();
    return () => clearTimeout(timer);
  });

  async function openContributor(url) {
    try { await openUrl(url); }
    catch (error) { console.error("Could not open the contributor page", error); }
  }

  const formatRole = (role) => typeof role === "string" ? role.trim().replace(/\b[a-z]/g, (c) => c.toUpperCase()) : "";
  const roleLine = (c) => (c.subroles ?? []).map(formatRole).filter(Boolean).join(" · ");

  const groups = $derived(credits.data?.groups ?? []);
  const source = $derived(credits.data?.source ?? "");
  const trackName = $derived(credits.data?.track_name || credits.track?.name || "Track credits");
  const artistLine = $derived((credits.track?.artist_names ?? []).join(", "));
  const total = $derived(contributorCount(credits.data));
  const filterable = $derived(total >= FILTERABLE_FROM);
  const tone = $derived(coverTone(credits.track?.cover_url ?? "", credits.track?.album_id || credits.track?.uri || ""));

  const filtered = $derived.by(() => {
    const q = query.trim().toLowerCase();
    if (!q) return groups;
    return groups
      .map((group) => {
        const groupHit = (group.title ?? "").toLowerCase().includes(q);
        const contributors = (group.contributors ?? []).filter(
          (c) => groupHit || (c.name ?? "").toLowerCase().includes(q)
            || (c.subroles ?? []).some((r) => String(r).toLowerCase().includes(q)),
        );
        return { ...group, contributors };
      })
      .filter((group) => group.contributors.length);
  });
  const matches = $derived(filtered.reduce((sum, g) => sum + (g.contributors?.length ?? 0), 0));
</script>

<dialog
  class="credits-dialog glass-overlay"
  class:compact
  use:modalDialog={{ open: readyToShow, onClose: closeCredits, focus: (el) => el.focus() }}
  tabindex="-1"
  aria-labelledby={titleId}
  aria-busy={credits.loading}
  data-credits-surface
  style:--tone-wash={tone.wash}
  style:--tone-glow={tone.glow}
>
  <div class="credits-sheet">
    <header class="credits-head">
      <div class="credits-identity">
        <Cover src={credits.track?.cover_url} id={credits.track?.album_id || credits.track?.uri || trackName} name={credits.track?.album_name || trackName} size={64} lg />
        <div class="credits-title-copy">
          <span class="tag credit">Credits</span>
          <h2 id={titleId}>{trackName}</h2>
          {#if artistLine}<p>{artistLine}</p>{/if}
        </div>
      </div>
      <button class="btn-round" aria-label="Close credits" title="Close" onclick={closeCredits}>
        <Icon name="x" size={16} />
      </button>
    </header>

    {#if !credits.loading && !credits.error && total}
      <div class="credits-tools">
        <p class="credits-summary">
          <span class="tnum">{total}</span> {total === 1 ? "contributor" : "contributors"}
          <span class="credits-sep" aria-hidden="true"></span>
          <span class="tnum">{groups.length}</span> {groups.length === 1 ? "role" : "roles"}
        </p>
        {#if filterable}
          <SearchField
            bind:value={query}
            className="credits-filter"
            iconSize={13}
            clearSize={12}
            placeholder="Find a name or role"
            ariaLabel="Filter credits"
            clearTitle="Clear filter"
            clearLabel="Clear filter"
          />
        {/if}
      </div>
    {/if}

    <div class="credits-body" aria-live="polite" use:scrollbar>
      {#if credits.loading}
        <div class="credits-loading" aria-label="Loading credits">
          <span class="skeleton line sm"></span>
          <span class="skeleton line lg"></span>
          <span class="skeleton line lg"></span>
        </div>
      {:else if credits.error}
        <div class="empty compact">
          <p class="h" role="alert">Credits unavailable</p>
          <p class="sub">{credits.error}</p>
        </div>
      {:else if filtered.length}
        {#each filtered as group, groupIndex (`${group.title}-${groupIndex}`)}
          <section class="credits-group">
            <h3 class="credits-group-head">
              <span class="credits-group-title">{group.title}</span>
              <span class="credits-group-count tnum">{group.contributors.length}</span>
            </h3>
            <ul class="credits-people">
              {#each group.contributors as contributor, index (`${contributor.id || contributor.uri || contributor.name}-${index}`)}
                {@const roles = roleLine(contributor)}
                <li>
                  {#if contributor.url}
                    <span
                      class="credit-link"
                      role="link"
                      tabindex="0"
                      aria-label={`Open ${contributor.name} in your browser`}
                      onclick={() => openContributor(contributor.url)}
                      onkeydown={(e) => (e.key === "Enter" || e.key === " ") && (e.preventDefault(), openContributor(contributor.url))}
                    >
                      <span class="credit-name">{contributor.name}</span>
                      <Icon name="fwd" size={11} />
                    </span>
                  {:else}
                    <span class="credit-name credit-plain">{contributor.name}</span>
                  {/if}
                  {#if roles}<span class="credit-roles">{roles}</span>{/if}
                </li>
              {/each}
            </ul>
          </section>
        {/each}
      {:else if query}
        <div class="empty compact">
          <p class="h">No match for “{query}”</p>
          <p class="sub">Nothing in these {total} contributors matches that name or role.</p>
        </div>
      {:else}
        <div class="empty compact">
          <p class="h">No credits listed</p>
          <p class="sub">Spotify did not return contributor details for this track.</p>
        </div>
      {/if}
    </div>

    <footer class="credits-foot">
      {#if query && filtered.length}
        <span class="credit-source"><span class="tnum">{matches}</span> of <span class="tnum">{total}</span> shown</span>
      {:else if source}
        <span class="credit-source">{source}</span>
      {/if}
      <button class="pill" onclick={closeCredits}>Close</button>
    </footer>
  </div>
</dialog>
