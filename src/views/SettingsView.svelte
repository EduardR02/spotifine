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
    installOrUpdateSoloist, resetSoloistSession, consumeBannerSoloistSwitch,
  } from "../lib/soloist.svelte.js";

  const REDIRECT_URI = "http://127.0.0.1:5589/personal-api/callback";
  const DASHBOARD = "https://developer.spotify.com/dashboard";
  const SOLOIST_DOCS = "https://developer.spotify.com/documentation/soloist";
  const GUIDE = "https://github.com/EduardR02/spotifine#likes-follows-and-devices";

  const BACKENDS = [
    { value: "builtin", label: "Built-in (320 kbps)" },
    { value: "soloist", label: "Spotify Soloist (Lossless)" },
  ];

  const SOLOIST_QUALITIES = [
    { value: "auto", label: "Set in Spotify app" },
    { value: "normal", label: "Normal (96 kbps)" },
    { value: "high", label: "High (160 kbps)" },
    { value: "very_high", label: "Very high (320 kbps)" },
    { value: "lossless", label: "Lossless" },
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
  $effect(() => () => clearTimeout(soloistUpdateTimer));

  $effect(() => {
    if (route.name !== "settings" || route.id !== "playback-engine") return;
    tick().then(() => {
      playbackEngineSection?.scrollIntoView({ behavior: "smooth", block: "center" });
      soloistKeyInput?.focus();
    });
    return () => { consumeBannerSoloistSwitch(); };
  });

  $effect(() => {
    if (route.name !== "settings" || route.id !== "playback-engine" || !settingsState.loaded) return;
    const supported = soloist.status?.supported;
    if (appSettings.playback_backend === "soloist" || presentation.name || supported === false) {
      consumeBannerSoloistSwitch();
    } else if (supported === true && !backendSwitching && !soloistBusy && consumeBannerSoloistSwitch()) {
      untrack(() => switchBackend("soloist"));
    }
  });

  $effect(() => {
    if (soloistState === "ready" || soloistState === "needs_pairing") {
      soloistError = "";
    }
  });

  const currentBackend = $derived(requestedBackend ?? appSettings?.playback_backend ?? "builtin");
  const soloistActive = $derived(currentBackend === "soloist");
  const soloistState = $derived(
    soloist.status?.state === "off" && backendSwitching && requestedBackend === "soloist"
      ? (soloist.status?.has_api_key ? (soloist.status?.installed ? "starting" : "downloading") : "setup_required")
      : (soloist.status?.state ?? "off"),
  );
  const soloistNeedsSetup = $derived(soloistState === "setup_required" || soloistState === "needs_pairing");
  const soloistPending = $derived(["downloading", "starting", "updating", "needs_pairing"].includes(soloistState));

  async function switchBackend(backend) {
    if (!settingsState.loaded || backendSwitching || !!soloistBusy || backend === currentBackend) return;
    backendSwitching = true;
    requestedBackend = backend;
    backendError = "";
    soloistError = "";
    soloistUpdateNote = "";
    clearTimeout(soloistUpdateTimer);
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
    if (soloistBusy || backendSwitching) return;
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

  let audioOutputs = $state([]);
  let audioOutputsLoaded = $state(false);
  let audioOutputsLoading = $state(false);
  let audioOutputsError = $state("");
  let audioOutputsGeneration = 0;

  async function refreshAudioOutputs() {
    if (audioOutputsLoading) return;
    const current = ++audioOutputsGeneration;
    audioOutputsLoading = true;
    audioOutputsError = "";
    try {
      const list = await api.listAudioOutputDevices();
      if (current !== audioOutputsGeneration) return;
      audioOutputs = Array.isArray(list) ? list : [];
      audioOutputsLoaded = true;
    } catch (error) {
      if (current === audioOutputsGeneration) {
        audioOutputsError = String(error || "Could not list audio outputs.");
      }
    } finally {
      if (current === audioOutputsGeneration) audioOutputsLoading = false;
    }
  }

  const currentAudioOutput = $derived(
    requestedSettings.audioOutput ?? appSettings?.audio_output_device ?? "",
  );

  const audioOutputOptions = $derived.by(() => {
    const options = [{ value: "", label: "System default" }];
    const seen = new Set([""]);
    for (const device of audioOutputs) {
      if (!device?.id || seen.has(device.id)) continue;
      seen.add(device.id);
      options.push({ value: device.id, label: device.name });
    }
    if (currentAudioOutput && !seen.has(currentAudioOutput)) {
      options.push({
        value: currentAudioOutput,
        label: audioOutputsLoaded ? `${currentAudioOutput} (disconnected)` : currentAudioOutput,
      });
    }
    return options;
  });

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
        ? "Match loudness across tracks. Saved with Spotify for this device."
        : "Match loudness across tracks using Spotify's loudness tags, without compression. Briefly reconnects playback.",
      fallback: "Could not update volume normalization.",
      apply: (v) => api.setNormalisation(v),
    },
    {
      key: "freshnessShuffle",
      field: "freshness_shuffle",
      title: "Freshness-aware shuffle",
      description: "Prefer songs you haven't heard recently when shuffling, while keeping playback random. Takes effect on the next shuffle.",
      fallback: "Could not update freshness-aware shuffle.",
      apply: (v) => api.setFreshnessShuffle(v),
    },
    {
      key: "launchAtLogin",
      field: "launch_at_login",
      title: "Launch at login",
      description: "",
      fallback: "Could not update launch at login.",
      apply: (v) => api.setLaunchAtLogin(v),
    },
    {
      key: "startMinimized",
      field: "start_minimized",
      title: "Start minimized",
      description: "",
      fallback: "Could not update start minimized.",
      apply: (v) => api.setStartMinimized(v),
    },
    ...(os === "windows" ? [{
      key: "minimizeToTray",
      field: "minimize_to_tray",
      title: "Minimize to tray",
      descId: "tray-description",
      description: "",
      fallback: "Could not update minimize to tray.",
      apply: (v) => api.setMinimizeToTray(v),
    }] : []),
    {
      key: "animatedCanvas",
      field: "animated_canvas",
      title: "Animated Canvas",
      description: "Show looping Canvas videos in Now Playing. Turning this on also enables Canvas on your Spotify account.",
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
  $effect(() => {
    if (!settingsState.loaded || soloistActive) return;
    untrack(() => { refreshAudioOutputs(); });
    return () => { audioOutputsGeneration++; };
  });
</script>

{#snippet toggleRow({ key, title, description, descId = undefined, checked, fallback, apply, disabled = false })}
  <div class="set-row">
    <div>
      <div class="k">{title}</div>
      {#if description}<div class="d" id={descId}>{description}</div>{/if}
      {#if settingErrors[key]}<div class="inline-error" role="alert">{settingErrors[key]}</div>{/if}
    </div>
    <div class="set-ctl">
      <input
        class="set-check"
        type="checkbox"
        aria-label={title}
        aria-describedby={description ? descId : undefined}
        {checked}
        disabled={disabled || !settingsState.loaded || !!settingBusy}
        onchange={(event) => updateSetting(key, event.currentTarget.checked, apply, fallback)}
      />
    </div>
  </div>
{/snippet}

{#snippet cacheRow(kind, title, description, stats, meter = null)}
  <div class="set-row" data-cache-stat={kind}>
    <div>
      <div class="k">{title}</div>
      {#if description}<div class="d">{description}</div>{/if}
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
        description: soloistActive
          ? "Built-in engine only — Soloist reports playback directly to Spotify."
          : "Report plays to Spotify for listening history and recommendations. Local history is unaffected.",
        checked: requestedSettings.spotifyListening ?? appSettings?.spotify_listening_enabled ?? true,
        fallback: "Could not update Spotify listening history.",
        apply: (v) => api.setSpotifyListeningEnabled(v),
      })}
    </div>

    <div class="set-group personal-app">
      <h2>Likes, follows &amp; devices</h2>
      <p class="set-intro">
        Connect your own free Spotify developer app to like songs, follow artists, and play on other devices.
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
              Play on phones, speakers, or other Spotify apps from the player bar.
              {#if personalDevicesAuthorized()}Turning this off stops device checks without revoking access.{/if}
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
              Official Spotify engine with up to Lossless audio.
            {:else}
              320 kbps via librespot. Supports playback speed, song cuts/loops, and volume normalization. Switch to Soloist for Lossless audio or blocked accounts.
            {/if}
          </div>
          {#if backendError}<div class="inline-error" role="alert">{backendError}</div>{/if}
        </div>
        <div class="set-ctl">
          <Select
            label="Playback engine"
            options={BACKENDS}
            value={currentBackend}
            disabled={!settingsState.loaded || backendSwitching || !!soloistBusy || !!presentation.name || soloist.status?.supported === false}
            onchange={switchBackend}
          />
        </div>
      </div>

      {#if soloistActive}
        <div class="set-row">
          <div>
            <div class="k">Streaming quality</div>
            <div class="d">Lossless needs a Spotify plan that includes it. Songs already cached can keep the quality they were saved in.</div>
            {#if settingErrors.soloistQuality}<div class="inline-error" role="alert">{settingErrors.soloistQuality}</div>{/if}
          </div>
          <div class="set-ctl">
            <Select
              label="Streaming quality"
              options={SOLOIST_QUALITIES}
              value={requestedSettings.soloistQuality ?? appSettings?.soloist_quality ?? "auto"}
              disabled={!settingsState.loaded || !!settingBusy || !!presentation.name}
              onchange={(quality) => updateSetting("soloistQuality", quality, api.setSoloistQuality, "Could not change the streaming quality.")}
            />
          </div>
        </div>
        {#if soloistNeedsSetup}
          <ol class="setup">
            <li>
              <span class="step">1</span>
              <span class="step-copy">
                Create a personal Soloist API key in the
                <button class="link-more inline-link" onclick={() => openUrl(DASHBOARD).catch(() => {})}>Spotify developer dashboard</button>
                (<button class="link-more inline-link" onclick={() => openUrl(SOLOIST_DOCS).catch(() => {})}>docs</button>)
                and save it below.
              </span>
            </li>
            <li>
              <span class="step">2</span>
              <span class="step-copy">
                Open the official Spotify app once and select <strong>{soloist.status?.device_name || "Spotifine"}</strong> in the Devices menu to pair.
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
                placeholder={soloist.status?.has_api_key ? "Saved in system credential store" : "Paste your Soloist API key"}
                autocomplete="off"
                spellcheck="false"
                disabled={!!soloistBusy || backendSwitching || !!presentation.name}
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
            <button type="submit" class="pill accent" disabled={!!soloistBusy || backendSwitching || !soloistKey.trim() || !!presentation.name}>
              {soloistBusy === "key" ? "Saving…" : "Save"}
            </button>
            {#if soloist.status?.has_api_key}
              <button type="button" class="pill" disabled={!!soloistBusy || backendSwitching || !!presentation.name} onclick={() => soloistAction("clear", clearSoloistApiKey)}>Remove</button>
            {/if}
          </div>
        </form>

        <div class="set-row">
          <div>
            <div
              class="v status"
              class:ok={soloistState === "ready"}
              class:pending={soloistPending}
              class:bad={soloistState === "error" || !!soloist.error}
            >
              <span class="status-dot"></span>
              <span class="k status-text">
                {#if soloistState === "ready"}Ready · Paired as {soloist.status?.device_name || "Spotifine"}
                {:else if soloistState === "needs_pairing"}Waiting to pair — select "{soloist.status?.device_name || "Spotifine"}" in Spotify's Devices menu
                {:else if soloistState === "downloading"}Downloading Spotify Soloist…
                {:else if soloistState === "updating"}Updating Spotify Soloist…
                {:else if soloistState === "starting"}Starting Spotify Soloist…
                {:else if soloistState === "setup_required"}API key required
                {:else if soloistState === "error"}Could not start Spotify Soloist
                {:else}Standby{/if}
                {#if soloistState === "ready" && soloist.status?.stream_quality} · Streaming {soloist.status.stream_quality}{/if}
                {#if soloist.status?.version}<span class="soloist-version"> · {soloist.status.version}</span>{/if}
              </span>
            </div>
            {#if soloistUpdateNote}
              <div class="d soloist-note" role="status">{soloistUpdateNote}</div>
            {/if}
            {#if soloistError || soloist.error}
              <div class="inline-error" role="alert">{soloistError || soloist.error}</div>
            {/if}
          </div>
          <div class="set-ctl">
            {#if soloist.status?.logged_in}
              <button class="pill" disabled={!!soloistBusy || backendSwitching || soloistPending || !!presentation.name} onclick={() => soloistAction("repair", resetSoloistSession)}>
                {soloistBusy === "repair" ? "Resetting…" : "Re-pair"}
              </button>
            {/if}
            {#if soloist.status?.has_api_key}
              <button class="pill" disabled={!!soloistBusy || backendSwitching || soloistState === "downloading" || soloistState === "updating" || !!presentation.name} onclick={() => soloistAction("update", installOrUpdateSoloist)}>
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
      <div class="set-row audio-output-row">
        <div>
          <div class="k">Audio output</div>
          <div class="d">
            {#if soloistActive}
              Built-in engine only — Soloist uses your system's default audio output.
            {:else}
              Choose a local speaker or headphones, or follow your system default. Falls back to system default if unplugged.
            {/if}
          </div>
          {#if settingErrors.audioOutput || audioOutputsError}
            <div class="inline-error" role="alert">{settingErrors.audioOutput || audioOutputsError}</div>
          {/if}
        </div>
        <div class="set-ctl audio-output-ctl">
          <button
            type="button"
            class="btn-round audio-refresh"
            class:spinning={audioOutputsLoading}
            title="Refresh audio outputs"
            aria-label="Refresh audio outputs"
            disabled={soloistActive || audioOutputsLoading}
            onclick={refreshAudioOutputs}
          >
            <Icon name="refresh" size={14} />
          </button>
          <Select
            label="Audio output"
            options={audioOutputOptions}
            value={currentAudioOutput}
            disabled={!settingsState.loaded || !!settingBusy || soloistActive || !!presentation.name}
            onchange={(next) => updateSetting("audioOutput", next, (val) => api.setAudioOutputDevice(val || null), "Could not switch audio output.")}
          />
        </div>
      </div>
      {@render toggleRow({
        key: "rememberDeviceVolume",
        title: "Remember volume per output",
        descId: "remember-device-volume-description",
        description: "Keep a separate Spotifine volume for each local audio device (built-in engine only).",
        checked: requestedSettings.rememberDeviceVolume ?? appSettings?.remember_device_volume ?? false,
        fallback: "Could not update per-device volume memory.",
        apply: (v) => api.setRememberDeviceVolume(v),
        disabled: soloistActive || !!presentation.name,
      })}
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
      {@render cacheRow("audio", "Audio cache", "", cacheStats.audio, audioMeter)}
      <div class="set-row" data-cache-limit>
        <div>
          <div class="k">Audio cache limit</div>
          <div class="d">Applies after restart.</div>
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
      {@render cacheRow("covers", "Cover cache", "", cacheStats.covers)}
      <div class="set-row">
        <div>
          <div class="k">Cache activity</div>
          <div class="d">{cacheStats.error ?? "Artwork is cached as you browse."}</div>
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
  .soloist-version { margin-left: 2px; font-family: var(--font-mono); font-size: var(--t-11); color: var(--fg-3); font-weight: var(--w-reg); }
  .soloist-note { margin-top: 2px; color: var(--foam); }
  .audio-output-ctl { gap: var(--s2); min-width: 0; }
  .audio-output-ctl :global(.sel-btn) { max-width: 260px; }
  .audio-output-ctl :global(.sel-value) { min-width: 0; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
  .audio-output-ctl :global(.sel-list) { max-width: 320px; max-height: 240px; overflow-y: auto; }
  .audio-output-ctl :global(.sel-list li span) { min-width: 0; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
  .audio-refresh { width: 28px; height: 28px; flex: none; }
  .audio-refresh.spinning :global(.icon) { animation: audio-refresh-spin 0.9s linear infinite; }
  @keyframes audio-refresh-spin { to { transform: rotate(360deg); } }
  .engine-error-row { grid-template-columns: minmax(0, 1fr); }
  .compact .personal-app .set-row,
  .compact .audio-output-row { grid-template-columns: minmax(0, 1fr); gap: var(--s3); }
  .compact .personal-app .set-ctl,
  .compact .audio-output-ctl { justify-content: flex-start; flex-wrap: wrap; }
</style>
