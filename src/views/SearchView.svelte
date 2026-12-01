<script>
  import { untrack } from "svelte";
  import { search, api, navigate, navigateArtist, focusSearch, queueSearch, retrySearch, playback, togglePlay, session } from "../lib/state.svelte.js";
  import { playAlbumById, playPlaylistById, cardPlay } from "../lib/play.js";
  import { coverTone } from "../lib/covertone.svelte.js";
  import TrackList from "../components/TrackList.svelte";
  import Cover from "../components/Cover.svelte";
  import Icon from "../components/Icon.svelte";
  import MediaCard from "../components/MediaCard.svelte";
  import SkeletonRows from "../components/SkeletonRows.svelte";
  import { playlistSubtitle } from "../lib/artist.js";

  const tracks = $derived(search.results?.tracks ?? []);
  const albums = $derived(search.results?.albums ?? []);
  const playlists = $derived(search.results?.playlists ?? []);
  const artists = $derived(search.results?.artists ?? []);
  const shows = $derived(search.results?.shows ?? []);
  const episodes = $derived(search.results?.episodes ?? []);
  const empty = $derived(!tracks.length && !albums.length && !playlists.length && !artists.length && !shows.length && !episodes.length);
  const visibleTracks = $derived(tracks.slice(0, 5));

  const TOP_LABEL = { track: "Song", album: "Album", artist: "Artist", playlist: "Playlist", show: "Podcast", episode: "Episode" };
  const top = $derived.by(() => {
    const ranked = search.results?.top;
    if (!ranked) return null;
    let hit = ranked;
    if (ranked.kind === "episode") {
      const episode = episodes.find((item) => item.track.uri === ranked.uri);
      if (!episode) return null;
      hit = { ...episode.track, kind: "episode", show_name: episode.show_name };
    }
    const sub = hit.kind === "artist" ? ""
      : hit.kind === "playlist" ? hit.owner || playlistSubtitle(hit)
      : hit.kind === "show" ? hit.publisher
      : hit.kind === "episode" ? hit.show_name
      : (hit.artist_names ?? []).join(", ");
    return { ...hit, label: TOP_LABEL[hit.kind] ?? "Result", sub };
  });

  function openTop() {
    if (!top) return;
    const row = top.kind === "track" ? tracks.find((t) => t.id === top.id) : null;
    if (row) keep("track", row);
    else if (top.kind !== "track") keep(top.kind, top, top.sub);
    if (top.kind === "artist") return navigateArtist(top.id, top.name);
    if (top.kind !== "track") return navigate(top.kind, top.id);
    const at = tracks.findIndex((t) => t.id === top.id);
    playError = "";
    api.playQueue(at >= 0 ? tracks : [top], Math.max(at, 0), "search").catch((e) => { playError = String(e); });
  }

  function playEpisode(episode) {
    playError = "";
    keep("episode", episode.track, episode.show_name);
    if (episode.track.uri === playback.current_uri) { togglePlay(); return; }
    api.playQueue([episode.track], 0, `episode:${episode.track.id}`).catch((e) => { playError = String(e); });
  }

  function playTrack(i) {
    playError = "";
    if (tracks[i]) keep("track", tracks[i]);
    if (tracks.length) api.playQueue(tracks, i, "search").catch((e) => { playError = String(e); });
  }

  const openPlaylist = (pl) => { keep("playlist", pl, pl.owner || playlistSubtitle(pl)); navigate("playlist", pl.id); };
  const openAlbum = (al) => { keep("album", al, al.artist_names.join(", ")); navigate("album", al.id); };
  const openShow = (show) => { keep("show", show, show.publisher); navigate("show", show.id); };
  const openEpisode = (ep) => { keep("episode", ep.track, ep.show_name); navigate("episode", ep.track.id); };
  const openArtist = (ar) => { keep("artist", ar); navigateArtist(ar.id, ar.name); };

  const busy = $state({ id: "" });
  let playError = $state("");

  async function play(id, load, failure) {
    playError = "";
    playError = await cardPlay(busy, id, () => load(id), failure);
  }

  const searchCause = $derived.by(() => {
    const raw = search.error;
    if (!raw) return "";
    if (search.link?.error) return raw;
    if (!(playback.ready === true && playback.auth_state === "ready")) return "Spotify hasn't finished connecting.";
    return raw === "Search could not load. Try again." ? "" : raw;
  });

  const RECENTS_PREFIX = "sr.recent-searches";
  const OPENED_PREFIX = "sr.search-opened";
  const MAX_HISTORY = 8;
  const storageKey = (prefix, account) => (account ? `${prefix}.${encodeURIComponent(account)}` : "");
  const validRecent = (s) => typeof s === "string" && s.trim();
  const validOpened = (e) => e && typeof e.id === "string" && typeof e.name === "string" && TOP_LABEL[e.kind] &&
    (e.kind !== "track" || typeof e.track?.uri === "string");

  function readList(key, valid) {
    if (!key) return [];
    try {
      const raw = JSON.parse(localStorage.getItem(key) ?? "[]");
      return Array.isArray(raw) ? raw.filter(valid).slice(0, MAX_HISTORY) : [];
    } catch {
      return [];
    }
  }
  function writeList(key, list) {
    if (!key) return;
    try { localStorage.setItem(key, JSON.stringify(list)); } catch {}
  }

  let recents = $state([]);
  let opened = $state([]);

  $effect(() => {
    session.accountEpoch;
    const account = session.username;
    recents = readList(storageKey(RECENTS_PREFIX, account), validRecent);
    opened = readList(storageKey(OPENED_PREFIX, account), validOpened);
  });

  function writeRecents(next) {
    recents = next.slice(0, MAX_HISTORY);
    writeList(storageKey(RECENTS_PREFIX, session.username), recents);
  }
  function writeOpened(next) {
    opened = next.slice(0, MAX_HISTORY);
    writeList(storageKey(OPENED_PREFIX, session.username), opened);
  }

  function remember(q) {
    const lower = q.toLowerCase();
    writeRecents([q, ...recents.filter((r, i) => {
      const other = r.toLowerCase();
      return other !== lower && !(i === 0 && (lower.startsWith(other) || other.startsWith(lower)));
    })]);
  }

  function keep(kind, item, sub = "") {
    const entry = {
      kind, id: item.id, name: item.name,
      sub: kind === "track" ? (item.artist_names ?? []).join(", ") : sub || "",
      cover_url: item.cover_url ?? "", cover_urls: item.cover_urls ?? [],
      track: kind === "track" ? $state.snapshot(item) : null,
    };
    writeOpened([entry, ...opened.filter((e) => !(e.kind === kind && e.id === item.id))]);
  }

  function reopen(entry) {
    writeOpened([entry, ...opened.filter((e) => e !== entry)]);
    if (entry.kind === "artist") return navigateArtist(entry.id, entry.name);
    if (entry.kind !== "track") return navigate(entry.kind, entry.id);
    playError = "";
    if (entry.track.uri === playback.current_uri) return togglePlay();
    api.playQueue([$state.snapshot(entry.track)], 0, "search").catch((e) => { playError = String(e); });
  }

  function rerun(q) {
    search.query = q;
    remember(q);
    queueSearch(q);
  }

  $effect(() => {
    if (!search.results || search.link) return;
    untrack(() => {
      const q = search.query.trim();
      if (q) remember(q);
    });
  });
</script>

<section class="view page">
  <div class="search-intro">
    <h1 class="page-title">
      {search.link ? (search.results?.tracks?.[0]?.name ?? "Open a Spotify link") : search.submitted && search.query ? `Results for “${search.query}”` : "Search"}
    </h1>
    <p class="search-status" class:on={search.busy && (!!search.results || !!search.link)} role="status">
      {search.busy ? (search.link ? "Opening Spotify link…" : "Searching…") : ""}
    </p>
  </div>

  {#if !search.submitted}
    {#if opened.length}
      <div class="section search-idle">
        <div class="section-head">
          <h2 class="section-title">Recent</h2>
          <button class="link-more" onclick={() => writeOpened([])}>Clear</button>
        </div>
        <div class="recent-grid">
          {#each opened as entry (entry.kind + entry.id)}
            {@const playing = entry.kind === "track" && entry.track.uri === playback.current_uri}
            <div class="recent glass-card" class:playing>
              <button class="recent-open" title={entry.kind === "track" ? `Play ${entry.name}` : undefined} onclick={() => reopen(entry)}>
                <Cover src={entry.cover_url} srcs={entry.cover_urls} id={entry.id} name={entry.name} size={40} circle={entry.kind === "artist"} />
                <span class="recent-copy">
                  <span class="recent-name">{entry.name}</span>
                  <span class="recent-sub">
                    {#if playing}<Icon name={playback.playing ? "pause" : "play"} size={9} />{/if}
                    {entry.sub ? `${TOP_LABEL[entry.kind]} · ${entry.sub}` : TOP_LABEL[entry.kind]}
                  </span>
                </span>
              </button>
              <button class="recent-x" title="Remove" aria-label={`Remove ${entry.name}`} onclick={() => writeOpened(opened.filter((e) => e !== entry))}>
                <Icon name="x" size={11} />
              </button>
            </div>
          {/each}
        </div>
      </div>
    {/if}
    {#if recents.length}
      <div class="section" class:search-idle={!opened.length}>
        <div class="section-head">
          <h2 class="section-title">Searches</h2>
          <button class="link-more" onclick={() => writeRecents([])}>Clear</button>
        </div>
        <div class="chips">
          {#each recents as q (q)}
            <span class="chip">
              <button class="label" onclick={() => rerun(q)}>{q}</button>
              <button class="x" title="Remove" onclick={() => writeRecents(recents.filter((r) => r !== q))}>
                <Icon name="x" size={11} />
              </button>
            </span>
          {/each}
        </div>
      </div>
    {/if}
    {#if !opened.length && !recents.length}
      <div class="empty">
        <p class="h">Search all of Spotify.</p>
        <p class="sub">Songs, albums, artists, playlists and audio podcasts come back from one query, and a pasted Spotify link opens directly. What you open from here is kept on this page.</p>
      </div>
    {/if}
    {#if playError}<p class="inline-error" role="alert">{playError}</p>{/if}
  {:else if search.error && !search.results}
    <div class="empty failed" role="alert">
      <p class="h">{search.link ? "This link couldn't open." : "Search couldn't load."}</p>
      {#if searchCause}<p class="why">{searchCause}</p>{/if}
      <div class="actions">
        {#if search.link?.error}
          <button class="pill" onclick={focusSearch}>Edit link</button>
        {:else}
          <button class="pill" onclick={retrySearch}>Try again</button>
        {/if}
      </div>
    </div>
  {:else if !search.results}
    <div class="search-split" aria-busy="true" aria-label="Searching">
      <div class="split-top">
        <div class="section-head"><h2 class="section-title">Top result</h2></div>
        <div class="top-result glass-card sk-top">
          <span class="skeleton" style="width:92px;height:92px;border-radius:var(--r3)"></span>
          <span style="min-width:0;display:block">
            <span class="skeleton line" style="width:74%;height:24px;margin:0"></span>
            <span class="skeleton line" style="width:44%;height:12px;margin:10px 0 0"></span>
          </span>
        </div>
      </div>
      <div class="split-songs">
        <div class="section-head"><h2 class="section-title">Songs</h2></div>
        <SkeletonRows count={5} trailing />
      </div>
    </div>

    {#each ["Playlists", "Albums", "Artists"] as heading (heading)}
      <div class="section" aria-hidden="true">
        <div class="section-head"><h2 class="section-title">{heading}</h2></div>
        <div class="grid">
          <SkeletonRows kind="cards" count={6} circle={heading === "Artists"} />
        </div>
      </div>
    {/each}
  {:else if empty}
    <div class="empty">
      <p class="h">No results for “{search.query}”.</p>
      <p class="sub">Check the spelling, or try a shorter query.</p>
      <div class="actions">
        <button class="pill" onclick={focusSearch}><Icon name="search" size={14} />Try another search</button>
      </div>
    </div>
    {#if search.error}
      <p class="inline-error" role="status">{search.error} <button class="link-more" onclick={retrySearch}>Try again</button></p>
    {/if}
  {:else}
    <div class="search-split">
      {#if top}
        {@const topTone = coverTone(top.cover_url || top.cover_urls, top.id)}
        <div class="split-top">
          <div class="section-head"><h2 class="section-title">Top result</h2></div>
          <button
            class="top-result glass-card"
            style:--tone-wash={topTone.wash}
            style:--tone-glow={topTone.glow}
            onclick={openTop}
          >
            <Cover src={top.cover_url} srcs={top.cover_urls ?? []} id={top.id} name={top.name} size={92} lg circle={top.kind === "artist"} />
            <span class="top-copy">
              <span class="top-kind">{top.label}</span>
              <span class="top-name">{top.name}</span>
              {#if top.sub}<span class="top-sub">{top.sub}</span>{/if}
            </span>
          </button>
        </div>
      {/if}

      {#if tracks.length}
        <div class="split-songs">
          <div class="section-head">
            <h2 class="section-title">Songs</h2>
            {#if !search.link && tracks.length > visibleTracks.length}
              <button class="link-more" onclick={() => navigate("search-songs", search.query)}>
                See all<Icon name="fwd" size={12} />
              </button>
            {/if}
          </div>
          <TrackList tracks={visibleTracks} playFrom={playTrack} showAlbum={false} showHead={false} disableWindowing queueContext="search" />
        </div>
      {/if}
    </div>
    {#if search.error}
      <p class="inline-error" role="status">{search.error} <button class="link-more" onclick={retrySearch}>Try again</button></p>
    {/if}

    {#if playlists.length}
      <div class="section">
        <div class="section-head"><h2 class="section-title">Playlists</h2></div>
        <div class="grid">
          {#each playlists as pl (pl.id)}
            <MediaCard
              id={pl.id}
              name={pl.name}
              sub={playlistSubtitle(pl)}
              src={pl.cover_url}
              srcs={pl.cover_urls ?? []}
              onOpen={() => openPlaylist(pl)}
              onPlay={() => { keep("playlist", pl, pl.owner || playlistSubtitle(pl)); play(pl.id, playPlaylistById, "Could not play this playlist."); }}
              playDisabled={!!busy.id}
              playBusy={busy.id === pl.id}
            />
          {/each}
        </div>
      </div>
    {/if}

    {#if albums.length}
      <div class="section">
        <div class="section-head"><h2 class="section-title">Albums</h2></div>
        <div class="grid">
          {#each albums as al (al.id)}
            <MediaCard
              id={al.id}
              name={al.name}
              sub={[al.year || null, al.artist_names.join(", ")].filter(Boolean).join(" · ")}
              src={al.cover_url}
              onOpen={() => openAlbum(al)}
              onPlay={() => { keep("album", al, al.artist_names.join(", ")); play(al.id, playAlbumById, "Could not play this release."); }}
              playDisabled={!!busy.id}
              playBusy={busy.id === al.id}
            />
          {/each}
        </div>
      </div>
    {/if}

    {#if playError}<p class="inline-error" role="alert">{playError}</p>{/if}

    {#if shows.length}
      <div class="section">
        <div class="section-head"><h2 class="section-title">Podcasts</h2></div>
        <div class="grid">
          {#each shows as show (show.id)}
            <MediaCard
              id={show.id}
              name={show.name}
              sub={show.publisher || "Podcast"}
              src={show.cover_url}
              onOpen={() => openShow(show)}
            />
          {/each}
        </div>
      </div>
    {/if}

    {#if episodes.length}
      <div class="section">
        <div class="section-head"><h2 class="section-title">Episodes <span class="section-note">audio only</span></h2></div>
        <div class="grid">
          {#each episodes as ep (ep.track.id)}
            {@const epPlaying = ep.track.uri === playback.current_uri && playback.playing}
            <MediaCard
              id={ep.track.id}
              name={ep.track.name}
              sub={ep.show_name}
              src={ep.track.cover_url}
              onOpen={() => openEpisode(ep)}
              onPlay={ep.track.unavailable ? null : () => playEpisode(ep)}
              playIcon={epPlaying ? "pause" : "play"}
              playLabel={`${epPlaying ? "Pause" : "Play"} ${ep.track.name}`}
            />
          {/each}
        </div>
      </div>
    {/if}

    {#if artists.length}
      <div class="section">
        <div class="section-head"><h2 class="section-title">Artists</h2></div>
        <div class="grid">
          {#each artists as ar (ar.id)}
            <MediaCard id={ar.id} name={ar.name} sub="Artist" src={ar.cover_url} circle onOpen={() => openArtist(ar)} />
          {/each}
        </div>
      </div>
    {/if}
  {/if}
</section>
