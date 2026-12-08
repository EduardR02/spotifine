<script>
  import { tick, untrack } from "svelte";
  import {
    playback,
    route,
    session,
    ui,
    cacheStats,
    refreshCacheStats,
    clearCache,
    api,
    appSettings,
    settingsState,
    openAuthUrl,
    isLoggedOut,
    presentation,
  } from "../lib/state.svelte.js";
  import Icon from "../components/Icon.svelte";
  import Cover from "../components/Cover.svelte";
  import { openUrl } from "@tauri-apps/plugin-opener";
  import { avatar, loadAvatar } from "../lib/avatar.svelte.js";
  import { writeClipboard } from "../lib/spotify-link.js";
  import ConfirmDialog from "../components/ConfirmDialog.svelte";
  import Select from "../components/Select.svelte";
  import { formatBytes } from "../lib/time.js";
  import { os } from "../lib/window-frame.svelte.js";
  import UpdateControl from "../components/UpdateControl.svelte";
  import {
    personal, personalConnected, personalDevicesAuthorized, configurePersonal,
    authorizePersonal, disconnectPersonal,
  } from "../lib/personal.svelte.js";
  import {
    soloist, setPlaybackBackend, saveSoloistApiKey, clearSoloistApiKey,
    installOrUpdateSoloist, resetSoloistSession,
  } from "../lib/soloist.svelte.js";

  const REDIRECT_URI = "http://127.0.0.1:5589/personal-api/callback";
  const DASHBOARD = "https://developer.spotify.com/dashboard";
  const SOLOIST_DOCS = "https://developer.spotify.com/documentation/soloist";
  const GUIDE = "https://github.com/EduardR02/spotifine#likes-follows-and-devices";

  const BACKENDS = [
    { value: "builtin", label: "Built-in (320 kbps)" },
    { value: "soloist", label: "Spotify Soloist (Lossless)" },
  ];

  let soloistKey = $state("");
  let soloistKeyVisible = $state(false);
  let soloistBusy = $state("");
  let soloistError = $state("");
  let soloistUpdateNote = $state("");
  let soloistUpdateTimer = 0;
  let backendSwitching = $state(false);
  let requestedBackend = $state(null);
  let backendError = $state("");
  let playbackEngineSection = $state(null);
  let soloistKeyInput = $state(null);
  let autoSwitchedFromBanner = false;
  $effect(() => () => clearTimeout(soloistUpdateTimer));

  $effect(() => {
    if (route.name !== "settings" || route.id !== "playback-engine" || !settingsState.loaded) return;
    untrack(() => {
      if (!autoSwitchedFromBanner && currentBackend !== "soloist" && !presentation.name && soloist.status?.supported !== false) {
        autoSwitchedFromBanner = true;
        switchBackend("soloist");
      }
      tick().then(() => {
        playbackEngineSection?.scrollIntoView({ behavior: "smooth", block: "center" });
        soloistKeyInput?.focus();
      });
    });
  });

  const currentBackend = $derived(requestedBackend ?? appSettings?.playback_backend ?? "builtin");
  const soloistActive = $derived(currentBackend === "soloist");
  const soloistState = $derived(soloist.status?.state ?? "off");
  const soloistPending = $derived(["downloading", "starting", "updating", "needs_pairing"].includes(soloistState));

  async function switchBackend(backend) {
    if (!settingsState.loaded || backendSwitching || backend === currentBackend) return;
    backendSwitching = true;
    requestedBackend = backend;
    backendError = "";
    soloistError = "";
    soloistUpdateNote = "";
    try {
      await setPlaybackBackend(backend);
    } catch (error) {
      backendError = String(error || "Could not switch playback engine.");
    } finally {
      requestedBackend = null;
      backendSwitching = false;
    }
  }

  async function soloistAction(kind, action) {
    if (soloistBusy) return;
    soloistBusy = kind;
    soloistError = "";
    soloistUpdateNote = "";
    clearTimeout(soloistUpdateTimer);
    try {
      const outcome = await action();
      if (kind === "update" && outcome?.message) {
        soloistUpdateNote = outcome.message;
        soloistUpdateTimer = setTimeout(() => { soloistUpdateNote = ""; }, 5000);
      }
    } catch (error) {
      soloistError = String(error);
    } finally {
      if (soloistBusy === kind) soloistBusy = "";
    }
  }

  async function submitSoloistKey() {
    const trimmed = soloistKey.trim();
    if (!trimmed) return;
    await soloistAction("key", async () => {
      await saveSoloistApiKey(trimmed);
      soloistKey = "";
      soloistKeyVisible = false;
    });
  }

  let clientId = $state("");
  let clientIdVisible = $state(false);
  const storedClientId = $derived(personal.status?.client_id ?? "");
  const clientIdDirty = $derived(clientId.trim() !== storedClientId);
  let uriCopied = $state(false);
  let uriTimer = 0;
  $effect(() => () => clearTimeout(uriTimer));
  async function copyRedirect() {
    uriCopied = await writeClipboard(REDIRECT_URI);
    clearTimeout(uriTimer);
    if (uriCopied) uriTimer = setTimeout(() => (uriCopied = false), 1400);
  }

  const compact = $derived((ui.paneWidth || 1200) < 560);
  let personalBusy = $state(false);
  let personalError = $state("");
  $effect(() => {
    const stored = personal.status?.client_id;
    if (stored !== undefined) untrack(() => { clientId = stored; });
  });
  async function personalAction(action) {
    if (personalBusy) return;
    personalBusy = true;
    personalError = "";
    try { await action(); }
    catch (error) { personalError = String(error); }
    finally { personalBusy = false; }
  }

  const username = $derived(playback.username || session.username);
  $effect(() => { loadAvatar(session.username); });

  let clearTarget = $state(null), clearing = $state(false), clearError = $state("");
  let settingBusy = $state("");
  const requestedSettings = $state({});
  const settingErrors = $state({});

  const CACHE_LIMITS = [
    { value: 1024, label: "1 GiB" },
    { value: 2048, label: "2 GiB" },
    { value: 4096, label: "4 GiB" },
    { value: 8192, label: "8 GiB" },
    { value: 0, label: "Unlimited" },
  ];

  const clearCopy = $derived(
    clearTarget === "audio"
      ? { title: "Clear audio cache?", message: "Playback will stop and the current queue will be cleared. Downloaded audio will be fetched again when needed." }
      : { title: "Clear cover cache?", message: "Cached artwork will be removed and downloaded again as pages are opened." },
  );

  function requestClear(kind) {
    clearTarget = kind;
    clearError = "";
  }

  async function confirmClear() {
    if (!clearTarget || clearing) return;
    clearing = true;
    clearError = "";
    try {
      await clearCache(clearTarget);
      clearTarget = null;
    } catch (error) {
      clearError = String(error || "Could not clear the cache.");
    } finally {
      clearing = false;
    }
  }

  const cacheLimitMb = $derived(appSettings?.audio_cache_limit_mb ?? 0);
  const cacheFill = $derived(
    cacheLimitMb > 0 && cacheStats.audio
      ? Math.min(1, cacheStats.audio.bytes / (cacheLimitMb * 1024 * 1024))
      : null,
  );

  async function updateSetting(key, requested, update, fallbackMessage) {
    if (!settingsState.loaded || settingBusy) return;
    settingBusy = key;
    requestedSettings[key] = requested;
    settingErrors[key] = "";
    try {
      await tick();
      await update(requested);
    } catch (error) {
      settingErrors[key] = String(error || fallbackMessage);
    } finally {
      delete requestedSettings[key];
      if (settingBusy === key) settingBusy = "";
    }
  }

  async function allowDevices() {
    await authorizePersonal(true);
    if (appSettings.devices_enabled === false) await api.setDevicesEnabled(true);
  }

  const PLAYBACK_TOGGLES = $derived([
    {
      key: "normalisation",
      field: "normalisation",
      title: "Volume normalization",
      description: soloistActive
        ? "Built-in engine only — Spotify Soloist uses the Normalize volume setting from your Spotify app instead."
        : "Levels tracks using Spotify's loudness tags, so quiet and loud masters play at a similar volume. Constant per-track gain only — it can turn tracks down but never compresses or limits dynamics. Switching briefly reconnects playback.",
      fallback: "Could not update volume normalization.",
      apply: (v) => api.setNormalisation(v),
    },
    {
      key: "launchAtLogin",
      field: "launch_at_login",
      title: "Launch at login",
      description: "Starts Spotifine when you sign in.",
      fallback: "Could not update launch at login.",
      apply: (v) => api.setLaunchAtLogin(v),
    },
    {
      key: "startMinimized",
      field: "start_minimized",
      title: "Start minimized",
      description: "Opens the window minimized; closing it still exits the app.",
      fallback: "Could not update start minimized.",
      apply: (v) => api.setStartMinimized(v),
    },
    ...(os === "windows" ? [{
      key: "minimizeToTray",
      field: "minimize_to_tray",
      title: "Minimize to tray",
      descId: "tray-description",
      description: "Minimize to the notification area instead of the taskbar. Click the tray icon to reopen Spotifine. Closing the window still quits.",
      fallback: "Could not update minimize to tray.",
      apply: (v) => api.setMinimizeToTray(v),
    }] : []),
    {
      key: "animatedCanvas",
      field: "animated_canvas",
      title: "Animated Canvas",
      description: "Show Spotify's looping Canvas videos in the Now playing panel. Turning this on also turns Canvas on for your Spotify account, as Spotify's own Videos and Canvas setting does; turning it off only hides Canvas here.",
      fallback: "Could not update animated Canvas.",
      apply: async (v) => {
        let refused = "";
        if (v) await api.enableAccountCanvas().catch((err) => { refused = String(err); });
        await api.setAnimatedCanvas(v);
        if (refused) throw `Shown here, but Spotify didn't turn Canvas on for your account: ${refused}`;
      },
    },
  ]);

  $effect(() => { refreshCacheStats().catch(() => {}); });
</script>

{#snippet toggleRow({ key, title, description, descId = undefined, checked, fallback, apply })}
  <div class="set-row">
    <div>
      <div class="k">{title}</div>
      <div class="d" id={descId}>{description}</div>
      {#if settingErrors[key]}<div class="inline-error" role="alert">{settingErrors[key]}</div>{/if}
    </div>
    <div class="set-ctl">
      <input
        class="set-check"
        type="checkbox"
        aria-label={title}
        aria-describedby={descId}
        {checked}
        disabled={!settingsState.loaded || !!settingBusy}
        onchange={(event) => updateSetting(key, event.currentTarget.checked, apply, fallback)}
      />
    </div>
  </div>
{/snippet}

{#snippet cacheRow(kind, title, description, stats, meter = null)}
  <div class="set-row" data-cache-stat={kind}>
    <div>
      <div class="k">{title}</div>
      <div class="d">{description}</div>
    </div>
    <div class="set-ctl">
      <span class="v" aria-live="polite">
        {#if stats}
          <span class="tnum">{stats.files}</span> files
          <span class="v-sep" aria-hidden="true"></span>
          <strong class="tnum">{formatBytes(stats.bytes)}</strong>
        {:else if cacheStats.loading}
          Measuring…
        {:else}
          Unavailable
        {/if}
      </span>
      <button class="pill warn" onclick={() => requestClear(kind)}>Clear</button>
    </div>
    {@render meter?.()}
  </div>
{/snippet}

<section class="view page settings-page" class:compact>
  <div class="settings-intro"><h1 class="page-title">Settings</h1></div>

  <div class="set">
    <div class="set-group">
      <h2>Account</h2>
      {#if isLoggedOut()}
        <div class="set-row">
          <div>
            <div class="k">Not signed in</div>
            <div class="d">{playback.auth_url ? "Opens Spotify in your browser to authorise this device." : "Waiting for Spotify sign-in to be ready…"}</div>
          </div>
          <div class="set-ctl">
            <button class="pill accent" disabled={!playback.auth_url || session.authPending} onclick={openAuthUrl}>
              <Icon name="login" size={15} />{session.authPending ? "Opening…" : "Log in"}
            </button>
          </div>
        </div>
      {:else}
        <div class="set-row account-row">
          <div class="account-who">
            <Cover src={avatar.url} id={username || "account"} name={username || "?"} size={40} circle />
            <div>
              <div class="k">{username || "Signed in"}</div>
              <div class="d">Spotify account</div>
            </div>
          </div>
          {#if !presentation.name}
            <div class="set-ctl">
              <button class="pill" onclick={() => api.logout().catch(() => {})}><Icon name="logout" size={14} />Log out</button>
            </div>
          {/if}
        </div>
      {/if}
      {#if session.error}
        <div class="set-row">
          <div>
            <div class="k">Last session error</div>
            <div class="inline-error" role="alert">{session.error}</div>
          </div>
          <div class="set-ctl"><span class="dot warn"></span></div>
        </div>
      {/if}
      {@render toggleRow({
        key: "spotifyListening",
        title: "Listening history & personalization",
        descId: "spotify-listening-description",
        description: "Let Spotify record what you listen to, as its own app normally does, for your listening history and personalized recommendations. Off stops additional listening reports from this app; your local history stays. Spotify still receives the requests needed to stream music.",
        checked: requestedSettings.spotifyListening ?? appSettings?.spotify_listening_enabled ?? true,
        fallback: "Could not update Spotify listening history.",
        apply: (v) => api.setSpotifyListeningEnabled(v),
      })}
    </div>

    <div class="set-group personal-app">
      <h2>Likes, follows &amp; devices</h2>
      <p class="set-intro">
        Your own free Spotify developer app, for this same account, lets Spotifine like songs,
        follow artists and people, and play on your other devices.
        <button class="link-more inline-link" onclick={() => openUrl(GUIDE).catch(() => {})}>Setup guide</button>
      </p>
      {#if !personalConnected()}
        <ol class="setup">
          <li>
            <span class="step">1</span>
            <span class="step-copy">Create an app in the <button class="link-more inline-link" onclick={() => openUrl(DASHBOARD).catch(() => {})}>Spotify developer dashboard</button>.</span>
          </li>
          <li>
            <span class="step">2</span>
            <span class="step-copy">
              Add this redirect URI
              <span class="uri-chip">
                <code>{REDIRECT_URI}</code>
                <button class="btn-round uri-copy" class:on={uriCopied} title={uriCopied ? "Copied" : "Copy redirect URI"} aria-label="Copy redirect URI" onclick={copyRedirect}>
                  <Icon name={uriCopied ? "check" : "copy"} size={13} />
                </button>
              </span>
              and tick <strong>Web API</strong>.
            </span>
          </li>
          <li>
            <span class="step">3</span>
            <span class="step-copy">Paste its Client ID here, save, then choose <strong>Connect</strong>.</span>
          </li>
        </ol>
      {/if}
      <form class="set-row client-row" onsubmit={(e) => { e.preventDefault(); if (clientIdDirty) personalAction(() => configurePersonal(clientId)); }}>
        <label class="k" for="spotify-client-id">Client ID</label>
        <div class="set-ctl client-ctl">
          <span class="field client-field">
            <input id="spotify-client-id" type={clientIdVisible ? "text" : "password"} bind:value={clientId} placeholder="32 characters from your app" autocomplete="off" spellcheck="false" />
            <button type="button" class="field-btn" aria-controls="spotify-client-id" aria-pressed={clientIdVisible}
              title={clientIdVisible ? "Hide Client ID" : "Show Client ID"} aria-label={clientIdVisible ? "Hide Client ID" : "Show Client ID"}
              onclick={() => (clientIdVisible = !clientIdVisible)}>
              <Icon name={clientIdVisible ? "eye-off" : "eye"} size={14} />
            </button>
          </span>
          <button type="submit" class="pill accent" disabled={personalBusy || !clientIdDirty}>Save</button>
        </div>
      </form>
      <div class="set-row">
        <div>
          <div class="v status" class:ok={personalConnected()} class:bad={!!(personalError || personal.error)}>
            <span class="status-dot"></span>
            <span class="k status-text">
              {#if personalConnected()}Connected as {personal.status.account_id}
              {:else if personal.status?.connected}Connected as {personal.status.account_id}, not this account
              {:else if personal.status?.authorization_pending}Waiting for Spotify in your browser…
              {:else if personal.loading && !personal.status}Checking…
              {:else}Not connected{/if}
            </span>
          </div>
          {#if personalError || personal.error}<div class="inline-error" role="alert">{personalError || personal.error}</div>{/if}
        </div>
        <div class="set-ctl">
          {#if personal.status?.connected}
            <button class="pill" disabled={personalBusy} onclick={() => personalAction(disconnectPersonal)}>Disconnect</button>
          {:else}
            <button class="pill accent" disabled={personalBusy || !storedClientId || personal.status?.authorization_pending} onclick={() => personalAction(() => authorizePersonal(false))}>Connect</button>
          {/if}
        </div>
      </div>
      {#if personalConnected()}
        <div class="set-row">
          <div>
            <div class="k">Device access</div>
            <div class="d">
              Lets the player bar play on your other Spotify devices: a phone, a speaker, another Spotify app.
              {#if personalDevicesAuthorized()}Off hides them and stops every device check; Spotify keeps the permission, so turning it back on is instant.{/if}
            </div>
            {#if settingErrors.devices}<div class="inline-error" role="alert">{settingErrors.devices}</div>{/if}
          </div>
          <div class="set-ctl">
            {#if personalDevicesAuthorized()}
              <input
                class="set-check"
                type="checkbox"
                aria-label="Device access"
                checked={requestedSettings.devices ?? appSettings?.devices_enabled ?? true}
                disabled={!settingsState.loaded || !!settingBusy}
                onchange={(e) => updateSetting("devices", e.currentTarget.checked, api.setDevicesEnabled, "Could not update device access.")}
              />
            {:else}
              <button class="pill accent" disabled={personalBusy || personal.status?.authorization_pending} onclick={() => personalAction(allowDevices)}>Allow</button>
            {/if}
          </div>
        </div>
      {/if}
    </div>

    <div class="set-group personal-app" id="playback-engine" bind:this={playbackEngineSection}>
      <h2>Playback engine</h2>
      <div class="set-row">
        <div>
          <div class="k">Audio backend</div>
          <div class="d">
            {#if soloistActive}
              Official Spotify Soloist — up to 24-bit/44.1 kHz Lossless. Audio quality (320 kbps vs Lossless) and volume normalization follow your Spotify app's Spotify Connect settings; Spotifine keeps full control of your queue, shuffle, and cache limit.
            {:else}
              Built-in engine — 320 kbps with playback speed, song cuts &amp; loops, volume normalization, and instant micro-faded pause/play. Switch to Spotify Soloist for official Lossless audio or if Spotify restricts legacy playback keys on your account.
            {/if}
          </div>
          {#if backendError}<div class="inline-error" role="alert">{backendError}</div>{/if}
        </div>
        <div class="set-ctl">
          <Select
            label="Playback engine"
            options={BACKENDS}
            value={currentBackend}
            disabled={!settingsState.loaded || backendSwitching || !!presentation.name || soloist.status?.supported === false}
            onchange={switchBackend}
          />
        </div>
      </div>

      {#if soloistActive}
        {#if !soloist.status?.logged_in}
          <ol class="setup">
            <li>
              <span class="step">1</span>
              <span class="step-copy">
                Generate a personal Soloist API key in the
                <button class="link-more inline-link" onclick={() => openUrl(DASHBOARD).catch(() => {})}>Spotify developer dashboard</button>
                (<button class="link-more inline-link" onclick={() => openUrl(SOLOIST_DOCS).catch(() => {})}>Soloist docs</button>)
                and save it below. Spotifine downloads and updates Soloist automatically from Spotify.
              </span>
            </li>
            <li>
              <span class="step">2</span>
              <span class="step-copy">
                To link your account once: open the official Spotify app (phone, desktop, or web), open the <strong>Connect / Devices</strong> picker, and tap
                <strong>{soloist.status?.device_name || "Spotifine"}</strong>. After that first tap, Soloist remembers your session automatically.
              </span>
            </li>
          </ol>
        {/if}

        <form class="set-row client-row" onsubmit={(e) => { e.preventDefault(); submitSoloistKey(); }}>
          <label class="k" for="soloist-api-key">Soloist API key</label>
          <div class="set-ctl client-ctl">
            <span class="field client-field">
              <input
                id="soloist-api-key"
                bind:this={soloistKeyInput}
                type={soloistKeyVisible ? "text" : "password"}
                bind:value={soloistKey}
                placeholder={soloist.status?.has_api_key ? "Saved in system credential store" : "Paste your Spotify Soloist API key"}
                autocomplete="off"
                spellcheck="false"
                disabled={!!soloistBusy || !!presentation.name}
              />
              {#if soloistKey.length > 0}
                <button
                  type="button"
                  class="field-btn"
                  aria-controls="soloist-api-key"
                  aria-pressed={soloistKeyVisible}
                  title={soloistKeyVisible ? "Hide API key" : "Show API key"}
                  aria-label={soloistKeyVisible ? "Hide API key" : "Show API key"}
                  onclick={() => (soloistKeyVisible = !soloistKeyVisible)}
                >
                  <Icon name={soloistKeyVisible ? "eye-off" : "eye"} size={14} />
                </button>
              {/if}
            </span>
            <button type="submit" class="pill accent" disabled={!!soloistBusy || !soloistKey.trim() || !!presentation.name}>
              {soloistBusy === "key" ? "Saving…" : "Save"}
            </button>
            {#if soloist.status?.has_api_key}
              <button type="button" class="pill" disabled={!!soloistBusy || !!presentation.name} onclick={() => soloistAction("clear", clearSoloistApiKey)}>Remove</button>
            {/if}
          </div>
        </form>

        <div class="set-row">
          <div>
            <div
              class="v status"
              class:ok={soloistState === "ready"}
              class:pending={soloistPending}
              class:bad={soloistState === "error" || !!(soloistError || soloist.error)}
            >
              <span class="status-dot"></span>
              <span class="k status-text">
                {#if soloistState === "ready"}Ready · Paired as {soloist.status?.device_name || "Spotifine"}
                {:else if soloistState === "needs_pairing"}Waiting to pair — open Spotify's Devices menu and pick "{soloist.status?.device_name || "Spotifine"}" once
                {:else if soloistState === "downloading"}Downloading official Spotify Soloist…
                {:else if soloistState === "updating"}Updating Spotify Soloist…
                {:else if soloistState === "starting"}Starting Spotify Soloist…
                {:else if soloistState === "setup_required"}API key required
                {:else if soloistState === "error"}Could not start Spotify Soloist
                {:else}Standby{/if}
              </span>
            </div>
            {#if soloist.status?.version}
              <div class="d soloist-version">{soloist.status.version}</div>
            {/if}
            {#if soloistUpdateNote}
              <div class="d soloist-note" role="status">{soloistUpdateNote}</div>
            {/if}
            {#if soloistError || soloist.error}
              <div class="inline-error" role="alert">{soloistError || soloist.error}</div>
            {/if}
          </div>
          <div class="set-ctl">
            {#if soloist.status?.logged_in}
              <button class="pill" disabled={!!soloistBusy || soloistPending || !!presentation.name} onclick={() => soloistAction("repair", resetSoloistSession)}>
                {soloistBusy === "repair" ? "Resetting…" : "Re-pair"}
              </button>
            {/if}
            {#if soloist.status?.has_api_key}
              <button class="pill" disabled={!!soloistBusy || soloistState === "downloading" || soloistState === "updating" || !!presentation.name} onclick={() => soloistAction("update", installOrUpdateSoloist)}>
                {#if soloistBusy === "update"}Checking…
                {:else if soloist.status?.installed}Check for updates
                {:else}Download now{/if}
              </button>
            {/if}
          </div>
        </div>
      {/if}
    </div>

    <div class="set-group">
      <h2>Playback &amp; startup</h2>
      {#each PLAYBACK_TOGGLES as spec (spec.key)}
        {@render toggleRow({ ...spec, checked: requestedSettings[spec.key] ?? appSettings?.[spec.field] ?? false })}
      {/each}
    </div>

    <div class="set-group" data-cache-stats>
      <h2>Storage</h2>
      {#snippet audioMeter()}
        {#if cacheFill !== null}
          <div class="set-meter" style:--p={cacheFill}>
            <span class="set-meter-rail"><span class="set-meter-fill"></span></span>
            <span class="set-meter-note">
              <span class="tnum">{Math.round(cacheFill * 100)}%</span> of the
              {CACHE_LIMITS.find((o) => o.value === cacheLimitMb)?.label ?? ""} limit
            </span>
          </div>
        {/if}
      {/snippet}
      {@render cacheRow("audio", "Audio cache", "Downloaded audio retained for offline replay.", cacheStats.audio, audioMeter)}
      <div class="set-row" data-cache-limit>
        <div>
          <div class="k">Audio cache limit</div>
          <div class="d">Maximum downloaded audio kept on disk. Applies after the next restart.</div>
          {#if settingErrors.audioCacheLimit}<div class="inline-error" role="alert">{settingErrors.audioCacheLimit}</div>{/if}
        </div>
        <div class="set-ctl">
          <Select
            label="Audio cache limit"
            options={CACHE_LIMITS}
            value={requestedSettings.audioCacheLimit ?? cacheLimitMb}
            disabled={!settingsState.loaded || !!settingBusy}
            onchange={(mb) => Number.isFinite(mb) && updateSetting("audioCacheLimit", mb, api.setAudioCacheLimit, "Could not save the cache limit.")}
          />
        </div>
      </div>
      {@render cacheRow("covers", "Cover cache", "Artwork downloaded once, then served from disk.", cacheStats.covers)}
      <div class="set-row">
        <div>
          <div class="k">Cache activity</div>
          <div class="d">{cacheStats.error ?? "Artwork is fetched on demand and cached."}</div>
        </div>
        <div class="set-ctl">
          <button class="pill" onclick={() => refreshCacheStats().catch(() => {})} disabled={cacheStats.loading}>
            {cacheStats.loading ? "Measuring…" : "Refresh"}
          </button>
        </div>
      </div>
    </div>

    <div class="set-group"><h2>Updates</h2><UpdateControl /></div>

    {#if playback.error && playback.error !== session.error}
      <div class="set-group">
        <h2>Engine</h2>
        <div class="set-row engine-error-row">
          <div>
            <div class="k">Last engine error</div>
            <div class="inline-error" role="alert">{playback.error}</div>
          </div>
        </div>
      </div>
    {/if}
  </div>
</section>

{#if clearTarget}
  <ConfirmDialog
    open
    title={clearCopy.title}
    message={clearCopy.message}
    confirmLabel="Clear cache"
    busyLabel="Clearing…"
    busy={clearing}
    error={clearError}
    onConfirm={confirmClear}
    onCancel={() => { clearTarget = null; clearError = ""; }}
  />
{/if}

<style>
  .account-row .account-who { display: flex; align-items: center; gap: var(--s4); min-width: 0; }
  .account-row .account-who :global(.art) { flex: none; }
  .set-intro { max-width: 60ch; margin: var(--s1) 0 var(--s2); color: var(--fg-2); font-size: var(--t-12); line-height: 1.6; }
  .setup { list-style: none; margin: 0; padding: var(--s2) 0 var(--s1); display: grid; gap: var(--s3); }
  .setup li { display: flex; align-items: center; gap: var(--s3); color: var(--fg-1); font-size: var(--t-12); }
  .step {
    display: grid; place-items: center; width: 20px; height: 20px; flex: none;
    border-radius: var(--rf); box-shadow: inset 0 0 0 1px var(--line-2);
    color: var(--fg-2); font-family: var(--font-number); font-size: var(--t-11); font-weight: var(--w-med);
  }
  .step-copy { min-width: 0; line-height: 1.6; }
  .step-copy strong { color: var(--fg); font-weight: var(--w-semi); }
  .inline-link { font-size: inherit; color: var(--fg); text-decoration: underline; text-decoration-color: var(--line-2); text-underline-offset: 3px; }
  .inline-link:hover { text-decoration-color: currentColor; }
  .uri-chip {
    display: inline-flex; align-items: center; gap: var(--s2); min-width: 0; max-width: 100%;
    height: 28px; margin-left: var(--s2); padding: 0 2px 0 var(--s3); vertical-align: middle;
    border-radius: var(--rf); background: rgb(0 0 0 / 0.22); border: 1px solid rgba(255, 255, 255, 0.08);
  }
  .uri-chip code { min-width: 0; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; font-family: var(--font-mono); font-size: var(--t-11); color: var(--fg-1); user-select: all; }
  .uri-copy { width: 24px; height: 24px; }
  .client-row { align-items: center; }
  .client-ctl { flex: 1; min-width: 0; justify-content: flex-end; }
  .client-field { flex: 0 1 320px; min-width: 0; height: 34px; }
  .client-field input { font-family: var(--font-mono); font-size: var(--t-12); }
  .status-text { color: inherit; }
  .v.status.pending { color: var(--fg-1); }
  .v.status.pending .status-dot {
    background: var(--gold, #e6b450);
    box-shadow: 0 0 0 3px color-mix(in srgb, var(--gold, #e6b450) 18%, transparent);
  }
  .soloist-version { margin-top: 2px; font-family: var(--font-mono); font-size: var(--t-11); opacity: 0.72; }
  .soloist-note { margin-top: 2px; color: var(--foam); }
  .engine-error-row { grid-template-columns: minmax(0, 1fr); }
  .compact .personal-app .set-row { grid-template-columns: minmax(0, 1fr); gap: var(--s3); }
  .compact .personal-app .set-ctl { justify-content: flex-start; flex-wrap: wrap; }
</style>
