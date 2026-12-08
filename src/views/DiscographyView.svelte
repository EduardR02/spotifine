<script>
  import {
    detail,
    route,
    navigate,
    navigateArtist,
    playCatalogueContext,
    retryDetail,
  } from "../lib/state.svelte.js";
  import TrackList from "../components/TrackList.svelte";
  import Cover from "../components/Cover.svelte";
  import Icon from "../components/Icon.svelte";
  import Select from "../components/Select.svelte";
  import DetailShell from "../components/DetailShell.svelte";
  import SkeletonRows from "../components/SkeletonRows.svelte";
  import PagedFooter from "../components/PagedFooter.svelte";
  import { GROUPS, releaseKind, createCataloguePaging, sentinelLoader } from "../lib/discography.svelte.js";
  import { observeStuck } from "../lib/sticky.js";
  import { formatTotal } from "../lib/time.js";
  import { coverTone } from "../lib/covertone.svelte.js";

  const artist = $derived(detail.artist);
  const counts = $derived(artist?.release_counts ?? {});
  const tone = $derived(coverTone(artist?.cover_url || "", artist?.id || ""));
  const releaseTotal = $derived(GROUPS[0].types.reduce((sum, type) => sum + (counts[type] ?? 0), 0));
  const segments = $derived(
    GROUPS.filter((g) => g.id === "all" || (counts[g.id] ?? 0) > 0).map((g) => ({
      ...g,
      count: g.id === "all" ? releaseTotal : (counts[g.id] ?? 0),
    })),
  );

  const selectedGroup = (value) => (GROUPS.some((c) => c.id === value) ? value : "all");
  let group = $state(selectedGroup(route.param));
  let loadedRoute = `${route.id ?? ""}:${route.param ?? ""}`;
  $effect(() => {
    const key = `${route.id ?? ""}:${route.param ?? ""}`;
    if (key === loadedRoute) return;
    loadedRoute = key;
    group = selectedGroup(route.param);
  });
  const releaseTypes = $derived(GROUPS.find((g) => g.id === group)?.types ?? GROUPS[0].types);

  const SORTS = [
    { value: "catalogue", label: "Catalogue order" },
    { value: "newest", label: "Newest first" },
    { value: "oldest", label: "Oldest first" },
    { value: "az", label: "A – Z" },
  ];
  let sort = $state("catalogue");
  let sentinel = $state(null);

  const paging = createCataloguePaging({
    getId: () => artist?.id ?? "",
    releaseTypes: () => (GROUPS.find((g) => g.id === group)?.types ?? GROUPS[0].types),
    pageSize: 4,
  });

  const ordered = $derived.by(() => {
    const items = paging.releases.map((release, index) => ({ release, index }));
    if (sort === "catalogue") return items;
    if (sort === "az") {
      return items.sort((a, b) =>
        a.release.name.localeCompare(b.release.name, undefined, { sensitivity: "base" }) || a.index - b.index,
      );
    }
    const dir = sort === "oldest" ? 1 : -1;
    return items.sort((a, b) => {
      if (a.release.year == null && b.release.year == null) return a.index - b.index;
      if (a.release.year == null) return 1;
      if (b.release.year == null) return -1;
      return (a.release.year - b.release.year) * dir || a.index - b.index;
    });
  });

  function playFrom(releaseIndex, trackIndex) {
    let index = trackIndex;
    for (let i = 0; i < releaseIndex; i++) index += paging.releases[i].tracks.length;
    playCatalogueContext(paging.releases, artist.id, releaseTypes, paging.nextOffset, index).catch(() => {});
  }

  $effect(() => paging.reset());
  $effect(() => {
    paging.releases.length;
    return sentinelLoader(sentinel, () => paging.loadNext());
  });

  let controlSentinel = $state(null);
  let controlsStuck = $state(false);
  $effect(() => observeStuck(controlSentinel, (stuck) => (controlsStuck = stuck)));

  const guests = (release) => (release.artist_names ?? []).filter((name) => name && name !== artist?.name);
</script>

<DetailShell {tone} soft class="dx-page">
  {#if artist}
    <header class="dx-title-block">
      <button class="page-back" onclick={() => navigateArtist(artist.id, artist.name)}>
        <Icon name="back" size={13} />{artist.name}
      </button>
      <div class="dx-title-row">
        <h1 class="page-title">Discography</h1>
        <span class="section-count tnum">{releaseTotal}</span>
      </div>
    </header>

    <div class="dx-controls-sentinel" bind:this={controlSentinel} aria-hidden="true"></div>
    <div class="dx-controls" class:stuck={controlsStuck}>
      <div class="seg" role="tablist" aria-label="Release types">
        {#each segments as option (option.id)}
          <button
            class="seg-btn"
            class:on={group === option.id}
            role="tab"
            aria-selected={group === option.id}
            onclick={() => (group = option.id)}
          >
            {option.label}<span class="seg-n tnum">{option.count}</span>
          </button>
        {/each}
      </div>
      <Select options={SORTS} value={sort} label="Sort releases" onchange={(value) => (sort = value)} />
    </div>

    {#if group === "all"}
      <p class="dx-note">
        <Icon name="queue" size={13} />Playing anything here runs on through the rest of the catalogue.
      </p>
    {/if}

    {#each ordered as entry (entry.release.id)}
      {@const release = entry.release}
      {@const others = guests(release)}
      <article class="release">
        <div class="release-side">
          <div class="release-art">
            <Cover src={release.cover_url} id={release.id} name={release.name} size={148} lg raised />
            <button class="release-open" aria-label={`Open ${release.name}`} title={`Open ${release.name}`} onclick={() => navigate("album", release.id)}></button>
            <button class="release-play" aria-label={`Play ${release.name}`} title={`Play ${release.name}`} onclick={() => playFrom(entry.index, 0)}>
              <Icon name="play" size={16} />
            </button>
          </div>
        </div>
        <div class="release-body">
          <h3>
            <button class="release-name" onclick={() => navigate("album", release.id)}>{release.name}</button>
          </h3>
          <p class="release-meta">
            <span class="kind">{releaseKind(release)}</span>
            {#if release.year}<span class="num">{release.year}</span>{/if}
            <span class="sep">/</span><span class="num">{release.tracks.length} songs</span>
            {#if release.tracks.length}<span class="sep">/</span><span class="num">{formatTotal(release.tracks)}</span>{/if}
            {#if others.length}<span class="sep">/</span><span class="release-with">with {others.join(", ")}</span>{/if}
          </p>
          <TrackList
            tracks={release.tracks}
            playFrom={(trackIndex) => playFrom(entry.index, trackIndex)}
            showAlbum={false}
            showArt={false}
            showHead={false}
            showPlays
            nearbyWindow
            layoutKey={ordered}
            queueContext={`artist:${route.id ?? ""}`}
          />
        </div>
      </article>
    {/each}

    {#if !paging.releases.length && paging.loading}
      {#each Array.from({ length: 2 }) as _, i (i)}
        <article class="release" aria-hidden="true">
          <div class="release-side"><span class="skeleton release-sk-art"></span></div>
          <div class="release-body">
            <span class="skeleton line lg" style="height:26px;width:min(280px,60%)"></span>
            <span class="skeleton line sm" style="margin-bottom:var(--s5)"></span>
            <SkeletonRows count={6} art={false} wrap={false} />
          </div>
        </article>
      {/each}
    {/if}

    <PagedFooter
      bind:sentinel
      class="dx-foot"
      loading={paging.loading}
      count={paging.releases.length}
      total={paging.total}
      hasMore={paging.nextOffset != null}
      error={paging.error}
      onLoadMore={() => paging.loadNext()}
    />

    {#if !paging.loading && !paging.releases.length && !paging.error}
      <div class="empty">
        <p class="h">Nothing under this heading.</p>
        <p class="sub">Try another release type.</p>
      </div>
    {/if}
  {:else if detail.error}
    <header class="dx-title-block">
      <div class="dx-title-row"><h1 class="page-title">Discography</h1></div>
    </header>
    <div class="empty failed">
      <p class="h">This artist could not be loaded.</p>
      <p class="why">{detail.error}</p>
      <div class="actions"><button class="pill" onclick={retryDetail}>Try again</button></div>
    </div>
  {:else}
    <header class="dx-title-block">
      <span class="skeleton line sm"></span>
      <span class="skeleton line lg" style="height:40px;width:min(340px,60%)"></span>
    </header>
    <div class="dx-controls" aria-hidden="true">
      <span class="skeleton" style="width:min(420px,70%);height:36px;border-radius:18px"></span>
    </div>
  {/if}
</DetailShell>

<style>
  :global(.dx-page) { padding-top: var(--s5); }
  .dx-title-block { padding-bottom: var(--s4); }
  .dx-title-row { display: flex; align-items: baseline; gap: var(--s3); margin-top: var(--s2); }
  .dx-controls-sentinel { height: 0; pointer-events: none; }
  .dx-controls {
    position: sticky; top: var(--topbar-h); z-index: 20;
    display: flex; align-items: center; justify-content: space-between;
    gap: var(--s4) var(--s5); flex-wrap: wrap;
    padding: var(--s3) 0;
    background: transparent;
    transition: box-shadow var(--d2) var(--ease);
  }
  .dx-controls.stuck { box-shadow: inset 0 -1px 0 var(--line-2); }
  .dx-controls > :global(.sel) { margin-left: auto; }
  .dx-note {
    display: flex; align-items: center; gap: var(--s2);
    margin-top: var(--s2); padding-bottom: var(--s2);
    color: var(--fg-2); font-family: var(--font-small); font-size: var(--t-11);
  }
  .dx-note :global(svg) { color: var(--accent); flex: none; }
  .release { display: grid; grid-template-columns: 148px minmax(0, 1fr); gap: var(--s6); padding: var(--s6) 0; border-top: 1px solid var(--line); }
  .release-side { position: sticky; top: calc(var(--topbar-h) + 66px); align-self: start; }
  .release-art { position: relative; width: 148px; height: 148px; border-radius: var(--r3); }
  .release-sk-art { display: block; width: 148px; height: 148px; border-radius: var(--r3); }
  .release-open { position: absolute; inset: 0; z-index: 1; border-radius: var(--r3); background: none; }
  .release-play {
    position: absolute; right: var(--s2); bottom: var(--s2); z-index: 2;
    width: 34px; height: 34px; border-radius: var(--rf);
    display: grid; place-items: center;
    background: var(--accent) var(--bead); color: var(--accent-ink);
    box-shadow: var(--bead-edge), 0 8px 18px -4px rgba(0, 0, 0, 0.7);
    opacity: 0; transform: translateY(4px);
    transition: opacity var(--d1) var(--ease), transform var(--d2) var(--ease), background-color var(--d1) var(--ease);
  }
  .release-art:hover .release-play, :global(:root[data-kbd-nav]) .release-play:focus-visible, :global(:root[data-kbd-nav]) .release-open:focus-visible ~ .release-play { opacity: 1; transform: none; }
  .release-play:hover { background-color: var(--accent-hi); }
  .release-body h3 { margin: 0; }
  .release-name {
    max-width: 100%; text-align: left;
    font-family: var(--font-display); font-size: var(--t-20); font-weight: var(--w-bold);
    letter-spacing: -0.015em; line-height: 1.2; color: var(--fg);
    transition: color var(--d1) var(--ease);
  }
  .release-name:hover { color: var(--accent); }
  .release-meta {
    margin: var(--s1) 0 var(--s3); font-size: var(--t-12); color: var(--fg-2);
    display: flex; align-items: center; gap: var(--s2); flex-wrap: wrap;
  }
  .release-meta .sep { color: var(--fg-3); }
  .release-with { min-width: 0; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
  :global(.dx-foot) { min-height: 72px; display: grid; place-items: center; padding: var(--s4) 0; }
  @media (max-width: 760px) {
    .release { grid-template-columns: 1fr; }
    .release-side { position: static; }
  }
</style>
