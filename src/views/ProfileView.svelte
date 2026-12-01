<script>
  import { untrack } from "svelte";
  import { api, route, session, navigate, ui, setPageTitle } from "../lib/state.svelte.js";
  import { coverTone } from "../lib/covertone.svelte.js";
  import { detailArtSize } from "../lib/layout.js";
  import { rememberAvatar } from "../lib/avatar.svelte.js";
  import Cover from "../components/Cover.svelte";
  import FollowPill from "../components/FollowPill.svelte";
  import HeaderMenu from "../components/HeaderMenu.svelte";
  import CopyLinkItem from "../components/CopyLinkItem.svelte";
  import DetailShell from "../components/DetailShell.svelte";
  import MediaCard from "../components/MediaCard.svelte";
  import SkeletonRows from "../components/SkeletonRows.svelte";

  let profile = $state(null);
  let error = $state("");
  let loading = $state(false);
  let retry = $state(0);
  const username = $derived(route.id || session.username || "");
  const mine = $derived(!!profile && profile.username === session.username);
  const name = $derived(profile?.name?.trim() || profile?.username || "");
  const tone = $derived(coverTone(profile?.image_url, profile?.username || "profile"));
  const artSize = $derived(detailArtSize(ui.paneWidth));

  $effect(() => {
    const user = username;
    const account = session.username;
    retry;
    profile = null;
    error = "";
    loading = false;
    if (!account || !user) {
      error = "Sign in to Spotify to browse profiles.";
      return;
    }
    let active = true;
    loading = true;
    api.browseProfile(user).then((result) => {
      if (!result?.username || !Array.isArray(result.playlists)) throw new Error("Spotify returned an incomplete profile.");
      if (active) profile = result;
    })
      .catch((reason) => { if (active) error = String(reason); })
      .finally(() => { if (active) loading = false; });
    return () => { active = false; };
  });

  $effect(() => {
    if (!profile) return;
    untrack(() => {
      setPageTitle(name);
      if (profile.username === session.username) rememberAvatar(session.username, profile.image_url || "");
    });
  });
</script>

<DetailShell
  {tone}
  class="profile-page"
  busy={loading}
  ready={!!profile}
  {error}
  tag="Profile"
  {artSize}
  circleArt
  errorHeading="This profile could not be loaded."
  onRetry={() => retry++}
  showLibraryBack
  loadingLabel="Loading profile"
>
  {#snippet loadingBody()}
    <div class="grid section" aria-hidden="true">
      <SkeletonRows kind="cards" count={5} twoLines={false} />
    </div>
  {/snippet}

  <header class="detail-head">
    <Cover src={profile.image_url || ""} id={profile.username} {name} size={artSize} circle raised />
    <div>
      <span class="tag">Profile</span>
      <h1 class="detail-title" class:long={name.length > 44}>{name}</h1>
      <p class="detail-meta">
        <span class="num">{profile.playlists.length} public {profile.playlists.length === 1 ? "playlist" : "playlists"}</span>
      </p>
      <div class="actions">
        {#if !mine}<FollowPill username={profile.username} />{/if}
        <HeaderMenu label="Profile actions">
          {#snippet children(close)}
            <CopyLinkItem link={`https://open.spotify.com/user/${encodeURIComponent(profile.username)}`} {close} />
          {/snippet}
        </HeaderMenu>
      </div>
    </div>
  </header>

  <section class="section">
    <div class="section-head"><h2 class="section-title">Public playlists</h2></div>
    {#if !profile.playlists.length}
      <div class="empty">
        <p class="h">No public playlists.</p>
        <p class="sub">{mine ? "Playlists you make public on Spotify appear here." : "Nothing shared here yet."}</p>
      </div>
    {:else}
      <div class="grid">
        {#each profile.playlists as playlist (playlist.id)}
          <MediaCard
            id={playlist.id}
            name={playlist.name}
            sub={playlist.tracks_total ? `${playlist.tracks_total} songs` : "Playlist"}
            src={playlist.cover_url || ""}
            srcs={playlist.cover_urls ?? []}
            tone={false}
            onOpen={() => navigate("playlist", playlist.id)}
          />
        {/each}
      </div>
    {/if}
  </section>
</DetailShell>
