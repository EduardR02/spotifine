<script>
  import { untrack } from "svelte";
  import { api, route, session, navigate, ui, playback, isPlayingSource, togglePlay, setPageTitle, isCached } from "../lib/state.svelte.js";
  import { coverTone } from "../lib/covertone.svelte.js";
  import { detailArtSize } from "../lib/layout.js";
  import { spotifyLink } from "../lib/spotify-link.js";
  import Cover from "../components/Cover.svelte";
  import Icon from "../components/Icon.svelte";
  import HeaderMenu from "../components/HeaderMenu.svelte";
  import CopyLinkItem from "../components/CopyLinkItem.svelte";
  import Menu from "../components/Menu.svelte";
  import SearchField from "../components/SearchField.svelte";
  import DetailShell from "../components/DetailShell.svelte";
  import { observeLineClamp } from "../components/Biography.svelte";
  import { createRowWindow, collectIndices } from "../lib/virtual.svelte.js";
  import { createEpisodeWindow, orderEpisodes } from "../lib/episodes.js";

  let response = $state.raw(null);
  const data = $derived(response?.kind === route.name && response.id === route.id && response.epoch === session.accountEpoch ? response.value : null);
  const isShow = $derived(route.name === "show");
  const record = $derived(isShow ? data : data?.track);
  let error = $state(""), busy = $state(false), playError = $state(""), retry = $state(0);
  let expanded = $state(false), descriptionBody = $state(null), clipped = $state(false);
  let generation = 0;

  const publishedDate = new Intl.DateTimeFormat(undefined, { dateStyle: "medium" });
  const tone = $derived(coverTone(record?.cover_url, record?.id || "podcast"));
  const artSize = $derived(detailArtSize(ui.paneWidth));
  let query = $state(""), sort = $state("recent");
  const SORTS = [
    { value: "recent", label: "Newest first" },
    { value: "oldest", label: "Oldest first" },
    { value: "title", label: "Episode title" },
  ];
  let sortOpen = $state(false), sortButton = $state(null);
  const rid = $derived(isShow ? data?.rid : null);
  let episodeIndex = $state.raw(null);
  const episodeCount = $derived(episodeIndex?.length ?? data?.episode_count ?? 0);
  let indexError = $state(""), indexRetry = $state(0), searchRetry = $state(0);
  let searchResult = $state.raw(null);
  const term = $derived(query.trim().toLowerCase());
  const answer = $derived(searchResult?.rid === rid && searchResult?.term === term ? searchResult : null);
  const ordered = $derived(episodeIndex ? orderEpisodes(episodeIndex, sort) : []);
  const episodes = $derived(!term ? ordered : answer?.matches ? ordered.filter((pos) => answer.matches.has(pos)) : []);
  let rowOwner = $state.raw(null), details = $state.raw(null), rowMenu = $state.raw(null);

  $effect(() => {
    const handle = rid;
    indexRetry;
    episodeIndex = null;
    indexError = "";
    if (handle == null) return;
    let active = true;
    api.showEpisodeIndex(handle).then((idx) => { if (active) episodeIndex = idx; })
      .catch((r) => { if (active) indexError = String(r); });
    return () => { active = false; };
  });
  $effect(() => {
    const handle = rid, needle = term;
    searchRetry;
    searchResult = null;
    if (!episodeIndex || handle == null || !needle) return;
    let active = true;
    api.searchShowEpisodes(handle, needle)
      .then((positions) => { if (active) searchResult = { rid: handle, term: needle, matches: new Set(positions) }; })
      .catch((r) => { if (active) searchResult = { rid: handle, term: needle, error: String(r) }; });
    return () => { active = false; };
  });

  // Windowed episode rows.
  const ROW_H = 112;
  let pageElement = $state(null), listElement = $state(null), focusedEpisode = $state(null);
  const focusedRow = $derived.by(() => {
    const pos = rowMenu?.position ?? focusedEpisode;
    return pos == null ? -1 : episodes.indexOf(pos);
  });

  const win = createRowWindow({
    body: () => listElement,
    rowHeight: ROW_H,
    overscan: 6,
    length: () => episodes.length,
    observe: () => [pageElement],
    deps: () => [episodes],
    deferMeasure: true,
  });

  const renderedRows = $derived(
    collectIndices(win.first, win.last, episodes.length, focusedRow >= 0 ? [focusedRow - 1, focusedRow, focusedRow + 1] : []),
  );
  $effect(() => { rowOwner?.show(listElement ? renderedRows.map((i) => episodes[i]) : []); });

  function retainFocus(event) {
    const row = event.target.closest("[data-episode-index]");
    if (row) focusedEpisode = Number(row.dataset.episodePosition);
  }
  function releaseFocus(event) {
    if (!listElement?.contains(event.relatedTarget)) focusedEpisode = null;
  }

  function publication(value) {
    if (value == null) return "";
    const date = new Date(value);
    return Number.isFinite(date.getTime()) ? publishedDate.format(date) : "";
  }
  function length(ms) {
    const mins = Math.max(1, Math.round((Number(ms) || 0) / 60000));
    const h = Math.floor(mins / 60), m = mins % 60;
    return h ? (m ? `${h} hr ${m} min` : `${h} hr`) : `${m} min`;
  }
  const unavailable = (ep) => !ep.track || ep.track.unavailable;
  const paragraphs = $derived(String(data?.description ?? "").split(/\n\s*\n/).map((p) => p.trim()).filter(Boolean));

  $effect(() => {
    data?.description;
    return observeLineClamp(descriptionBody, () => expanded, (v) => (clipped = v));
  });

  $effect(() => {
    const kind = route.name, id = route.id, account = session.username, epoch = session.accountEpoch;
    retry;
    focusedEpisode = null;
    rowMenu = null;
    sortOpen = false;
    query = "";
    sort = "recent";
    win.setRange(0, 0);
    response = rowOwner = details = null;
    error = playError = "";
    expanded = busy = false;
    if (!account) { error = "Sign in to Spotify to browse podcasts."; return; }
    let active = true, ownedRid = null, owner = null;
    const close = () => { if (ownedRid != null) { api.closeShow(ownedRid).catch(() => {}); ownedRid = null; } };
    busy = true;
    (kind === "show" ? api.browseShow(id) : api.browseEpisode(id)).then((value) => {
      if (kind === "show") ownedRid = value?.rid;
      if (!active || epoch !== session.accountEpoch || route.name !== kind || route.id !== id || session.username !== account) { close(); return; }
      if (!(kind === "show" ? value?.id && ownedRid != null : value?.track?.id)) throw new Error("Spotify returned incomplete podcast details.");
      if (kind === "show") {
        const handle = ownedRid;
        owner = createEpisodeWindow((positions) => api.showEpisodeRows(handle, positions), (next) => { details = next; });
        rowOwner = owner;
      }
      response = { kind, id, epoch, value };
    }).catch((r) => { close(); if (active) error = String(r); })
      .finally(() => { if (active) busy = false; });
    return () => { active = false; generation++; owner?.dispose(); close(); };
  });
  $effect(() => { if (record?.name) untrack(() => setPageTitle(record.name)); });

  const playingUri = $derived(playback.current_uri);
  const playableEpisodes = $derived(episodes.filter((pos) => episodeIndex[pos][2]));
  const source = $derived(isShow ? `show:${data?.id ?? ""}` : `episode:${data?.track?.id ?? ""}`);
  const playingHere = $derived(isShow ? isPlayingSource(source) : !!record?.uri && record.uri === playingUri);

  async function startEpisodeQueue(position) {
    const started = generation;
    playError = "";
    try {
      if (isShow) {
        const selected = playableEpisodes.indexOf(position);
        if (selected >= 0) await api.playShowEpisodes(rid, playableEpisodes, selected);
      } else {
        await api.playQueue([data.track], 0, source);
      }
    } catch (r) { if (started === generation) playError = String(r); }
  }
  function play(episode, position) {
    if (unavailable(episode)) return;
    if (episode.track?.uri === playingUri) togglePlay();
    else startEpisodeQueue(position);
  }
  async function enqueue(episode) {
    if (unavailable(episode)) return;
    const started = generation;
    playError = "";
    try { await api.addQueue(episode.track, `show:${episode.show_id}`); }
    catch (r) { if (started === generation) playError = String(r); }
  }
  function playShow() {
    if (playingHere) { togglePlay(); return; }
    const first = playableEpisodes[0];
    if (first != null) startEpisodeQueue(first);
  }

  $effect(() => { route.id; query; sort; untrack(() => (rowMenu = null)); });
</script>

<DetailShell
  {tone}
  bind:element={pageElement}
  class="podcast-page"
  {busy}
  ready={!!data && !busy}
  {error}
  tag={isShow ? "Podcast" : "Episode"}
  {artSize}
  errorHeading={`This ${isShow ? "podcast" : "episode"} could not be loaded.`}
  onRetry={() => retry++}
  showLibraryBack
  loadingActions
  loadingLabel="Loading podcast details"
>
  <header class="detail-head">
    <Cover src={record.cover_url || ""} id={record.id} name={record.name} size={artSize} lg raised />
    <div>
      <span class="tag">{isShow ? "Podcast" : "Episode"}</span>
      <h1 class="detail-title podcast-title" class:long={record.name.length > 44}>{record.name}</h1>
      <p class="detail-meta">
        {#if isShow}
          {#if data.publisher}<span class="who">{data.publisher}</span><span class="sep">/</span>{/if}
          <span class="num">{episodeCount} {episodeCount === 1 ? "episode" : "episodes"}</span>
        {:else}
          {#if data.show_id}
            <button class="who" title="Go to podcast" onclick={() => navigate("show", data.show_id)}>{data.show_name || "Podcast"}</button>
            <span class="sep">/</span>
          {/if}
          {#if publication(data.published_at)}<span class="num">{publication(data.published_at)}</span><span class="sep">/</span>{/if}
          <span class="num">{length(record.duration_ms)}</span>
        {/if}
      </p>
      <div class="actions">
        {#if isShow}
          <button class="play-lg" title={playingHere ? (playback.playing ? "Pause" : "Resume") : "Play episodes in displayed order"} disabled={!playableEpisodes.length && !playingHere} onclick={playShow}>
            <Icon name={playingHere && playback.playing ? "pause" : "play"} size={22} />
          </button>
          <HeaderMenu label="Podcast actions">
            {#snippet children(close)}<CopyLinkItem link={spotifyLink("show", data.id)} {close} />{/snippet}
          </HeaderMenu>
        {:else}
          <button class="play-lg" title={playingHere ? (playback.playing ? "Pause" : "Resume") : "Play"} disabled={unavailable(data)} onclick={() => play(data)}>
            <Icon name={playingHere && playback.playing ? "pause" : "play"} size={22} />
          </button>
          <button class="btn-round lg" title="Add to queue" aria-label="Add to queue" disabled={unavailable(data)} onclick={() => enqueue(data)}>
            <Icon name="queue-add" size={20} />
          </button>
          <HeaderMenu label="Episode actions">
            {#snippet children(close)}
              {#if data.show_id}
                <button class="menu-item" role="menuitem" onclick={() => { close(); navigate("show", data.show_id); }}><Icon name="podcast" size={16} />Go to podcast</button>
              {/if}
              <CopyLinkItem link={spotifyLink("episode", record.id)} {close} />
            {/snippet}
          </HeaderMenu>
        {/if}
      </div>
      {#if !isShow && unavailable(data)}<p class="start-blocked">{record.unavailable_reason || "Audio is unavailable for this episode."}</p>{/if}
      {#if playError}<p class="inline-error" role="alert">{playError}</p>{/if}
    </div>
  </header>

  {#if isShow}
    {#if data.description}
      <div class="show-about">
        <p bind:this={descriptionBody} class:expanded>{data.description}</p>
        {#if clipped}
          <button class="link-more" aria-expanded={expanded} onclick={() => (expanded = !expanded)}>{expanded ? "Show less" : "Read more"}</button>
        {/if}
      </div>
    {/if}
    <section class="section episodes">
      <div class="section-head episode-tools">
        <h2 class="section-title">Episodes <span class="section-count">{episodeCount}</span></h2>
        <span class="episode-controls">
          <SearchField
            bind:value={query}
            className="sm episode-search"
            ariaLabel="Search show episodes"
            placeholder="Title or description"
            clearTitle="Clear episode search"
            clearLabel="Clear episode search"
            onkeydown={(e) => { if (e.key === "Escape") query = ""; }}
          />
          <button class="btn-round" class:on={sort !== "recent"} bind:this={sortButton}
            title={`Order · ${SORTS.find((o) => o.value === sort)?.label}`} aria-label="Order episodes"
            aria-haspopup="menu" aria-expanded={sortOpen} onclick={() => (sortOpen = !sortOpen)}>
            <Icon name="sort" size={17} />
          </button>
        </span>
      </div>
      {#if sortOpen}
        <Menu anchor={sortButton} align="end" label="Order episodes" onclose={() => (sortOpen = false)}>
          {#snippet children(close)}
            {#each SORTS as option (option.value)}
              <button class="menu-item" role="menuitemradio" aria-checked={sort === option.value} onclick={() => { sort = option.value; close(true); }}>
                {option.label}
                {#if sort === option.value}<span class="mark sort-mark"><Icon name="check" size={14} /></span>{/if}
              </button>
            {/each}
          {/snippet}
        </Menu>
      {/if}
      {#if term && answer?.matches}
        <p class="sub episode-results" role="status">{episodes.length} of {episodeCount} episodes match your search.</p>
      {/if}
      {#if indexError || answer?.error}
        <div class="empty failed" role="alert">
          <p class="h">{indexError ? "Episodes could not be loaded." : "Episode search failed."}</p>
          <p class="why">{indexError || answer.error}</p>
          <button class="pill" onclick={() => { if (indexError) indexRetry++; else searchRetry++; }}>Try again</button>
        </div>
      {:else if !episodeIndex || (term && !answer)}
        <p class="sub" role="status">{episodeIndex ? "Searching episodes…" : "Loading episodes…"}</p>
      {:else if !episodes.length}
        <div class="empty">
          <p class="h">{term ? "No matching episodes." : "No episodes yet."}</p>
          <p class="sub">{term ? "Try a different title or description." : "This podcast has nothing to play."}</p>
        </div>
      {:else}
        {#if details?.error}
          <p class="inline-error" role="alert">{details.error} <button class="link-more" onclick={() => rowOwner.retry()}>Try again</button></p>
        {/if}
        <div class="episode-list" bind:this={listElement} style:height={`${episodes.length * ROW_H}px`} style:--row={`${ROW_H}px`} onfocusin={retainFocus} onfocusout={releaseFocus}>
          {#each renderedRows as index (episodes[index])}
            {@const position = episodes[index]}
            {@const episode = details?.rows.get(position)}
            {#if episode}
              {@const date = publication(episode.published_at)}
              {@const current = !!episode.track?.uri && episode.track.uri === playingUri}
              <article class="ep-row" class:current class:unavailable={unavailable(episode)}
                data-episode-index={index} data-episode-position={position} data-episode-id={episode.track.id}
                style:top={`${index * ROW_H}px`}>
                <span class="ep-art">
                  <Cover src={episode.track.cover_url || data.cover_url || ""} id={episode.track.id} name={episode.track.name} size={60} />
                  {#if !unavailable(episode)}
                    <button class="ep-play" title={current ? (playback.playing ? "Pause" : "Resume") : "Play"} aria-label={`${current ? (playback.playing ? "Pause" : "Resume") : "Play"} ${episode.track.name}`} onclick={() => play(episode, position)}>
                      <span class="ep-play-disc"><Icon name={current && playback.playing ? "pause" : "play"} size={14} /></span>
                    </button>
                  {/if}
                </span>
                <div class="ep-copy">
                  <button class="ep-title" title={episode.track.name} onclick={() => navigate("episode", episode.track.id)}>{episode.track.name}</button>
                  <p class="ep-meta">
                    {#if date}<span>{date}</span><span class="ep-dot" aria-hidden="true"></span>{/if}
                    <span>{length(episode.track.duration_ms)}</span>
                    {#if isCached(episode.track)}
                      <span class="t-cached" title="Downloaded — this plays from the local cache"><Icon name="cached" size={13} /><span class="sr-only">Downloaded</span></span>
                    {/if}
                    {#if unavailable(episode)}
                      <span class="ep-dot" aria-hidden="true"></span><span class="ep-why">{episode.track.unavailable_reason || "Audio unavailable"}</span>
                    {/if}
                  </p>
                  {#if episode.description}<p class="ep-desc">{episode.description}</p>{/if}
                </div>
                <div class="ep-actions">
                  <button class="btn-round" title="Add to queue" aria-label={`Add ${episode.track.name} to queue`} disabled={unavailable(episode)} onclick={() => enqueue(episode)}>
                    <Icon name="queue-add" size={17} />
                  </button>
                  <button class="btn-round" title="More" aria-label={`More for ${episode.track.name}`} aria-haspopup="menu" aria-expanded={rowMenu?.episode === episode}
                    onclick={(e) => (rowMenu = rowMenu?.position === position ? null : { position, episode, anchor: e.currentTarget })}>
                    <Icon name="more" size={17} />
                  </button>
                </div>
              </article>
            {:else}
              <div class="ep-row" style:top={`${index * ROW_H}px`} aria-busy="true">
                <span class="art skeleton" style:width="60px" style:height="60px"></span>
                <span class="ep-title">{episodeIndex[position][0]}</span>
              </div>
            {/if}
          {/each}
        </div>
      {/if}
    </section>
  {:else if paragraphs.length}
    <section class="section episode-about">
      <div class="section-head"><h2 class="section-title">About</h2></div>
      <div class="about">{#each paragraphs as paragraph, i (i)}<p>{paragraph}</p>{/each}</div>
    </section>
  {/if}
</DetailShell>

{#if rowMenu}
  <Menu anchor={rowMenu.anchor} align="end" label="Episode actions" onclose={() => (rowMenu = null)}>
    {#snippet children(close)}
      <button class="menu-item" role="menuitem" onclick={() => { const id = rowMenu.episode.track.id; close(); navigate("episode", id); }}><Icon name="episode" size={16} />Open episode</button>
      <CopyLinkItem link={spotifyLink("episode", rowMenu.episode.track.id)} {close} />
    {/snippet}
  </Menu>
{/if}

<style>
  .podcast-title { text-wrap: balance; display: -webkit-box; -webkit-box-orient: vertical; -webkit-line-clamp: 3; line-clamp: 3; overflow: hidden; }
  .show-about { max-width: 68ch; margin: 0 0 var(--s2); }
  .show-about p { margin: 0 0 var(--s2); color: var(--fg-1); font-size: var(--t-13); line-height: 1.6; overflow-wrap: anywhere; display: -webkit-box; -webkit-box-orient: vertical; -webkit-line-clamp: 3; line-clamp: 3; overflow: hidden; }
  .show-about p.expanded { display: block; white-space: pre-line; }
  .episodes { margin-top: var(--s7); }
  .episode-list { position: relative; }
  .episode-tools { align-items: center; flex-wrap: wrap; }
  .episode-controls { display: flex; align-items: center; gap: var(--s2); margin-left: auto; }
  :global(.field.episode-search) { width: 240px; }
  .sort-mark { color: var(--accent); }
  .episode-results { margin: 0 0 var(--s3); font-family: var(--font-small); font-size: var(--t-11); color: var(--fg-3); }
  .ep-row { position: absolute; left: 0; right: 0; height: var(--row); display: grid; grid-template-columns: 60px minmax(0, 1fr) auto; align-items: center; gap: var(--s4); padding: 0 var(--s3); border-radius: var(--r2); transition: background-color var(--d1) var(--ease); }
  :global(:root[data-kbd-nav]) .ep-row:focus-within { background: var(--hover); }
  .ep-row:hover { background: var(--pool), var(--pool-rest); }
  .ep-row.current { background: var(--row-lit); }
  :global(:root[data-kbd-nav]) .ep-row.current:focus-within { background: var(--row-lit), var(--hover); }
  .ep-row.current:hover { background: var(--pool), var(--row-lit), var(--pool-rest); }
  .ep-row.current .ep-title { color: var(--accent); }
  .ep-art { position: relative; width: 60px; height: 60px; border-radius: var(--r1); }
  .ep-art :global(.art) { transition: filter var(--d1) var(--ease); }
  .ep-row:is(:hover, .current) .ep-art :global(.art), :global(:root[data-kbd-nav]) .ep-row:focus-within .ep-art :global(.art) { filter: brightness(0.62); }
  .ep-play { position: absolute; inset: 0; display: grid; place-items: center; border-radius: inherit; opacity: 0; transition: opacity var(--d1) var(--ease); }
  .ep-row:hover .ep-play, :global(:root[data-kbd-nav]) .ep-play:focus-visible, .ep-row.current .ep-play { opacity: 1; }
  .ep-play-disc { display: grid; place-items: center; width: 30px; height: 30px; border-radius: var(--rf); background: var(--accent) var(--bead); color: var(--accent-ink); box-shadow: var(--bead-edge), 0 6px 14px -4px rgba(0, 0, 0, 0.7); transition: background-color var(--d1) var(--ease), transform var(--d1) var(--ease); }
  .ep-play:hover .ep-play-disc { background-color: var(--accent-hi); }
  .ep-play:active .ep-play-disc { transform: scale(0.93); }
  .ep-copy { min-width: 0; display: flex; flex-direction: column; gap: 3px; }
  .ep-title { min-width: 0; max-width: 100%; text-align: left; color: var(--fg); font-size: var(--t-13); font-weight: var(--w-med); line-height: 1.35; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; transition: color var(--d1) var(--ease); }
  .ep-title:hover { text-decoration: underline; text-decoration-color: var(--line-2); text-underline-offset: 3px; }
  .ep-meta { display: flex; align-items: center; gap: var(--s2); min-width: 0; color: var(--fg-2); font-family: var(--font-small); font-size: var(--t-11); font-variant-numeric: tabular-nums; white-space: nowrap; }
  .ep-dot { width: 3px; height: 3px; border-radius: 50%; background: var(--fg-3); flex: none; }
  .ep-why { min-width: 0; overflow: hidden; text-overflow: ellipsis; }
  .ep-desc { margin-top: 2px; color: var(--fg-3); font-size: var(--t-12); line-height: 1.5; overflow-wrap: anywhere; display: -webkit-box; -webkit-box-orient: vertical; -webkit-line-clamp: 2; line-clamp: 2; overflow: hidden; }
  .ep-row:hover .ep-desc { color: var(--fg-2); }
  .ep-actions { display: flex; align-items: center; gap: 2px; opacity: 0; transition: opacity var(--d1) var(--ease); }
  .ep-row:hover .ep-actions, :global(:root[data-kbd-nav]) .ep-row:focus-within .ep-actions, .ep-actions:has([aria-expanded="true"]) { opacity: 1; }
  .ep-row.unavailable :is(.ep-art, .ep-title, .ep-desc) { opacity: 0.5; }
  .episode-about { max-width: 68ch; }
  .about p { margin: 0 0 var(--s4); color: var(--fg-1); font-size: var(--t-13); line-height: 1.7; white-space: pre-line; overflow-wrap: anywhere; user-select: text; }
  .about p:last-child { margin-bottom: 0; }
</style>
