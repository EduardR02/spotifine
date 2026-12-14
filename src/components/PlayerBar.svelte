<script>
  import { tick, untrack } from "svelte";
  import {
    playback,
    appSettings,
    api,
    togglePlay,
    navigate,
    positionMs,
    currentPositionMs,
    playheadVisible,
    playheadEpoch,
    playheadHeartbeat,
    playbackIdentity,
    ui,
    nowSaved,
    lookupSavedIn,
    invalidateSavedIn,
    session,
  } from "../lib/state.svelte.js";
  import { personalConnected, setLiked } from "../lib/personal.svelte.js";
  import Icon from "./Icon.svelte";
  import Cover from "./Cover.svelte";
  import ArtistLinks from "./ArtistLinks.svelte";
  import Slider from "./Slider.svelte";
  import DevicePicker from "./DevicePicker.svelte";
  import Menu from "./Menu.svelte";
  import GlassRim from "./GlassRim.svelte";
  import { makeEditTimeline } from "./track-edit.js";
  import { formatTime } from "../lib/time.js";
  import { morphLayout } from "../lib/layout.js";
  import { frost, haze } from "../lib/ambient.svelte.js";
  import {
    panel as nowPlayingPanel,
    nowPlayingShown,
    toggleNowPlayingPanel,
    togglePanelLyrics,
  } from "../lib/panel.svelte.js";
  import { scrollbar } from "../lib/scrollbar.js";
  import { CONTROL_OPTIONS, readControlProfiles, writeControlProfiles } from "../lib/player-bar-controls.js";
  import { listen } from "@tauri-apps/api/event";

  // Separate open/closed control presets persisted in player-bar-controls.js.
  const controlProfiles = $state(readControlProfiles());
  const controls = $derived(nowPlayingShown() ? controlProfiles.open : controlProfiles.closed);
  let playerBar = $state(null);
  let barMenu = $state(null);
  const current = $derived(playback.current_index >= 0 ? (playback.queue[playback.current_index] ?? null) : null);
  const isEpisode = $derived(!!current?.uri?.startsWith("spotify:episode:"));
  const isTrack = $derived(!!current?.uri?.startsWith("spotify:track:"));
  const lyricsActive = $derived(nowPlayingShown() && nowPlayingPanel.lyrics && isTrack);
  const lyricsDisabled = $derived(!current || isEpisode || !nowPlayingPanel.fits);
  const lyricsTitle = $derived(
    !nowPlayingPanel.fits
      ? "Lyrics need a wider window"
      : !current
        ? "Nothing playing"
        : isEpisode
          ? "Lyrics aren't available for podcasts"
          : lyricsActive
            ? "Hide lyrics"
            : "Lyrics",
  );
  const hasMark = $derived(controls.library && !!current && (nowSaved.refs.length > 0 || isTrack));
  const hasNow = $derived(controls.metadata || controls.artwork || hasMark);

  function openBarMenu(event) {
    const keyboard = event.type === "keydown";
    if (keyboard && event.key !== "ContextMenu" && !(event.shiftKey && event.key === "F10")) return;
    if (event.target.closest(".speed-menu, .p-saved-panel")) return;
    event.preventDefault();
    event.stopPropagation();
    speedOpen = false;
    savedHushed = true;
    savedHover = savedFocus = false;
    const rect = keyboard ? event.target.getBoundingClientRect() : null;
    barMenu = {
      at: keyboard ? { x: rect.left + rect.width / 2, y: rect.top } : { x: event.clientX, y: event.clientY },
    };
  }

  function toggleControl(key) {
    const profile = nowPlayingShown() ? controlProfiles.open : controlProfiles.closed;
    profile[key] = !profile[key];
    if (key === "speed" && !profile.speed) speedOpen = false;
    writeControlProfiles(controlProfiles);
  }

  $effect(() => { if (!controls.speed) speedOpen = false; });

  /** Single-in-flight throttled command sender keeping leading/trailing drag updates responsive. */
  function createThrottledSender({ intervalMs, send, allowed = () => true, formatError, onSettled }) {
    let pending = $state(null);
    let error = $state("");
    let active = null;
    let timer = null;
    let urgent = false;
    let sentAt = -Infinity;
    let disposed = false;

    async function flush() {
      clearTimeout(timer);
      timer = null;
      if (disposed || !allowed() || active !== null || pending === null) return;
      const delay = intervalMs - (performance.now() - sentAt);
      if (!urgent && delay > 0) { timer = setTimeout(flush, delay); return; }
      const target = pending;
      pending = null;
      active = target;
      urgent = false;
      sentAt = performance.now();
      try {
        await send(target);
      } catch (err) {
        if (!disposed && pending === null) error = formatError(err);
      } finally {
        active = null;
        if (!disposed) {
          if (pending === null) onSettled?.();
          else flush();
        }
      }
    }

    return {
      get pending() { return pending; },
      get error() { return error; },
      submit(next, currentVal, final = false) {
        error = "";
        pending = next === active || (active === null && next === currentVal) ? null : next;
        urgent = final;
        if (pending === null && active === null) onSettled?.();
        flush();
      },
      clear() {
        clearTimeout(timer);
        timer = null;
        pending = null;
      },
      mount() {
        disposed = false;
        return () => { disposed = true; clearTimeout(timer); pending = null; };
      },
    };
  }

  let dragPos = $state(null);
  let volumeControl = $state(null);
  let restoreVolume = $state(70);

  const volumeQueue = createThrottledSender({
    intervalMs: 50,
    send: (target) => api.setVolume(target),
    formatError: (err) => `Could not change volume: ${String(err)}`,
  });
  const volumePercent = $derived(volumeQueue.pending ?? playback.volume);

  $effect(() => { if (playback.volume > 0) restoreVolume = playback.volume; });
  $effect(() => volumeQueue.mount());

  function changeVolume(percent, final = false) {
    if (!Number.isFinite(percent)) return;
    volumeQueue.submit(Math.min(100, Math.max(0, Math.round(percent))), playback.volume, final);
  }

  function toggleMute() {
    if (volumePercent > 0) { restoreVolume = volumePercent; changeVolume(0, true); }
    else changeVolume(restoreVolume, true);
  }

  $effect(() => {
    const node = volumeControl;
    if (!node) return;
    let remainder = 0, lastWheelAt = -Infinity;
    const onWheel = (event) => {
      if (event.ctrlKey || event.metaKey || !Number.isFinite(event.deltaY) || !event.deltaY
        || Math.abs(event.deltaX) > Math.abs(event.deltaY)) return;
      event.preventDefault();
      const now = performance.now();
      const pixels = event.deltaY * (event.deltaMode === 1 ? 16 : event.deltaMode === 2 ? 100 : 1);
      const delta = Math.max(-10, Math.min(10, -pixels / 20));
      if (now - lastWheelAt > 200 || Math.sign(remainder) !== Math.sign(delta)) remainder = 0;
      lastWheelAt = now;
      remainder += delta;
      const steps = Math.trunc(remainder);
      if (!steps) return;
      remainder -= steps;
      untrack(() => changeVolume(volumePercent + steps));
    };
    node.addEventListener("wheel", onWheel, { passive: false });
    return () => node.removeEventListener("wheel", onWheel);
  });

  const localOutput = $derived(!playback.output_device_id);
  const soloistActive = $derived(localOutput && appSettings.playback_backend === "soloist");
  const dspOutput = $derived(localOutput && !soloistActive);
  const effectiveEdit = $derived(dspOutput ? (current?.effective_edit ?? null) : null);
  const editTimeline = $derived.by(() => makeEditTimeline(effectiveEdit, current?.duration_ms, playback.duration_ms));
  const editIndicator = $derived(effectiveEdit ? { label: "Edited", title: editTimeline.markerTitle } : null);

  const currentUri = $derived(current?.uri ?? null);
  $effect(() => {
    if (!controls.library) { untrack(invalidateSavedIn); return; }
    const uri = currentUri;
    session.username;
    untrack(() => { nowSaved.refs = []; lookupSavedIn(uri); });
  });
  $effect(() => {
    if (!controls.library) return;
    const event = listen("memberships_changed", () => lookupSavedIn(currentUri));
    return () => event.then((off) => off()).catch(() => {});
  });

  const inLiked = $derived(nowSaved.refs.some((ref) => ref.id === "liked"));
  const savedLabel = $derived(`Saved in ${nowSaved.refs.map((ref) => ref.name).join(", ")}`);
  let savedMark = $state(null), heart = $state(null), liking = $state(false);
  let savedGroup = $state(null), savedPanel = $state(null);
  let savedHover = $state(false), savedFocus = $state(false), savedHushed = $state(false);
  let savedAt = $state({ left: 0, bottom: 0, bridge: 0 });
  const savedOpen = $derived((savedHover || savedFocus) && !savedHushed);

  function placeSaved() {
    const rect = savedMark?.getBoundingClientRect();
    const bar = savedMark?.closest(".player")?.getBoundingClientRect();
    if (!rect || !bar) return;
    const bottom = window.innerHeight - bar.top + 8;
    savedAt = { left: Math.max(8, rect.left - 8), bottom, bridge: window.innerHeight - bottom - rect.top };
  }

  $effect(() => {
    const group = savedGroup;
    if (!group) return;
    let leaveTimer = 0;
    const handlers = [
      [group, "pointerenter", () => { clearTimeout(leaveTimer); if (!savedHover) placeSaved(); savedHover = true; }],
      [group, "pointerleave", () => { clearTimeout(leaveTimer); leaveTimer = setTimeout(() => { savedHover = false; if (!savedFocus) savedHushed = false; }, 120); }],
      [group, "focusin", () => untrack(() => { if (!savedFocus && !savedHover) placeSaved(); savedFocus = true; })],
      [group, "focusout", (e) => untrack(() => { if (group.contains(e.relatedTarget)) return; savedFocus = false; if (!savedHover) savedHushed = false; })],
      [group, "keydown", (e) => { if (e.key !== "Escape" || !savedOpen) return; e.preventDefault(); e.stopPropagation(); savedHushed = true; if (group.contains(document.activeElement)) savedMark?.focus(); }],
      [window, "resize", () => savedOpen && placeSaved()],
    ];
    for (const [target, ev, fn] of handlers) target.addEventListener(ev, fn);
    return () => {
      clearTimeout(leaveTimer);
      for (const [target, ev, fn] of handlers) target.removeEventListener(ev, fn);
      savedHover = savedFocus = savedHushed = false;
    };
  });

  $effect(() => {
    const panel = savedPanel;
    if (!panel) return;
    const open = panel.matches(":popover-open");
    if (savedOpen && !open) panel.showPopover();
    else if (!savedOpen && open) panel.hidePopover();
  });

  async function like(saved) {
    const uri = currentUri;
    if (!uri || liking || !personalConnected()) return;
    const hadFocus = document.activeElement === heart || !!savedMark?.parentElement?.contains(document.activeElement);
    liking = true;
    try {
      await setLiked([uri], saved);
    } catch (reason) {
      ui.error = `Could not ${saved ? "save to" : "remove from"} Liked Songs. ${reason instanceof Error ? reason.message : String(reason ?? "")}`.trim();
    } finally {
      liking = false;
    }
    if (!hadFocus || uri !== currentUri) return;
    await tick();
    (nowSaved.refs.length ? savedMark : heart)?.focus();
  }

  const HEART = "M12 20.2l-1.25-1.13C6.2 14.95 3.3 12.3 3.3 9.05 3.3 6.4 5.37 4.35 8 4.35c1.48 0 2.9.69 4 1.8 1.1-1.11 2.52-1.8 4-1.8 2.63 0 4.7 2.05 4.7 4.7 0 3.25-2.9 5.9-7.45 10.03L12 20.2Z";
  const pos = $derived(dragPos !== null ? dragPos : positionMs());
  const seekMotion = $derived({
    active: playback.playing && !playback.buffering && playheadVisible() && dragPos === null,
    getPosition: currentPositionMs,
    speed: playback.audible_playback_speed,
    syncEpoch: `${playbackIdentity()}:${playheadEpoch()}`,
    heartbeat: playheadHeartbeat(),
  });

  function cycleRepeat() {
    const order = ["off", "context", "track"];
    api.setRepeat(order[(order.indexOf(playback.repeat) + 1) % order.length]).catch(() => {});
  }
  const repeatTitle = $derived(
    playback.repeat === "track" ? "Repeat one" : playback.repeat === "context" ? "Repeat all" : "Repeat off",
  );

  // Speed is held in integer hundredths so 100/100 === 1.0 exactly.
  const SPEED_MIN = 50, SPEED_MAX = 400, SPEED_STEP = 5, SPEED_PRESETS = [75, 100, 150, 200];
  let speedDraft = $state(null);
  let speedOpen = $state(false);
  let speedButton = $state(null);
  let speedPlacement = $state(null);

  const speedQueue = createThrottledSender({
    intervalMs: 80,
    allowed: () => dspOutput,
    send: (target) => api.setPlaybackSpeed(target / 100),
    formatError: (err) => `Could not change speed: ${String(err)}`,
    onSettled: () => { speedDraft = null; },
  });

  const formatSpeed = (percent) => (percent / 100).toFixed(2).replace(/0$/, "");
  const SPEED_WIDEST = Array.from(
    { length: (SPEED_MAX - SPEED_MIN) / SPEED_STEP + 1 },
    (_, i) => formatSpeed(SPEED_MIN + i * SPEED_STEP),
  ).reduce((a, b) => (b.length > a.length ? b : a));
  const speedPercent = $derived(dspOutput ? (speedDraft ?? Math.round((playback.playback_speed || 1) * 100)) : 100);
  const speedLabel = $derived(formatSpeed(speedPercent));

  function commitSpeed(percent, final = false) {
    if (!dspOutput || !Number.isFinite(percent)) return;
    const next = Math.min(SPEED_MAX, Math.max(SPEED_MIN, Math.round(percent / SPEED_STEP) * SPEED_STEP));
    speedDraft = next;
    speedQueue.submit(next, Math.round(playback.playback_speed * 100), final);
  }

  $effect(() => speedQueue.mount());
  $effect(() => {
    if (dspOutput) return;
    speedOpen = false;
    speedDraft = null;
    speedQueue.clear();
  });

  function toggleSpeedMenu() {
    if (!dspOutput) return;
    if (speedOpen) { speedOpen = false; return; }
    const rect = speedButton?.getBoundingClientRect();
    if (!rect) return;
    const x = Math.min(Math.max(8, rect.left + rect.width / 2 - 140), Math.max(8, window.innerWidth - 288));
    speedPlacement = { x, top: null, bottom: window.innerHeight - rect.top + 8 };
    speedOpen = true;
  }

  function speedWheel(node) {
    const onWheel = (event) => {
      if (!dspOutput || event.ctrlKey || event.metaKey || !Number.isFinite(event.deltaY)
        || !event.deltaY || Math.abs(event.deltaX) > Math.abs(event.deltaY)) return;
      event.preventDefault();
      untrack(() => commitSpeed(speedPercent + (event.deltaY < 0 ? SPEED_STEP : -SPEED_STEP)));
    };
    node.addEventListener("wheel", onWheel, { passive: false });
    return { destroy: () => node.removeEventListener("wheel", onWheel) };
  }
</script>

{#snippet glassHeart()}
  <svg class="glass-heart" width="18" height="18" viewBox="0 0 24 24" aria-hidden="true" focusable="false">
    <defs>
      <linearGradient id="glass-heart-light" x1="0" y1="0" x2="0" y2="1">
        <stop class="gh-top" offset="0" />
        <stop class="gh-foot" offset="1" />
      </linearGradient>
    </defs>
    <path class="gh-edge" d={HEART} />
    <path class="gh-light" d={HEART} stroke="url(#glass-heart-light)" />
  </svg>
{/snippet}

<div class="player glass-chrome" use:frost bind:this={playerBar}
  role="toolbar" aria-label="Playback controls" tabindex="0"
  oncontextmenu={openBarMenu} onkeydown={openBarMenu}>
  <div class="p-body" class:compact-now={!controls.metadata} class:no-now={!hasNow}
    class:no-art={!controls.artwork} class:no-mark={!hasMark}>
    {#if hasNow}
    <div class="p-now" class:idle={!current}>
      {#if current}
        {#if controls.artwork}
        <button
          class="p-art-btn"
          title={isEpisode ? "Go to podcast" : "Go to album"}
          onclick={() => current.album_id && navigate(isEpisode ? "show" : "album", current.album_id)}
        >
          <Cover src={current.cover_url} id={current.album_id || current.uri} name={current.album_name || current.name} size={48} class="p-art" />
        </button>
        {/if}
        {#if controls.metadata}
        <span class="p-meta">
          <span class="p-title-line">
            {#if current.album_id}
              <button class="p-title" title={isEpisode ? "Go to podcast" : "Go to album"} onclick={() => navigate(isEpisode ? "show" : "album", current.album_id)}>{current.name}</button>
            {:else}
              <span class="p-title">{current.name}</span>
            {/if}
          </span>
          <ArtistLinks class="p-artists" track={current} />
        </span>
        {/if}
        {#if controls.library}
        {#if nowSaved.refs.length}
          <span class="p-saved" bind:this={savedGroup}>
            <button class="p-saved-trigger" bind:this={savedMark} aria-label={savedLabel} aria-expanded={savedOpen} aria-controls="p-saved-panel">
              <span class="p-saved-mark"><Icon name="check" size={10} /></span>
            </button>
            <span
              id="p-saved-panel"
              class="p-saved-panel glass-overlay"
              popover="manual"
              role="group"
              aria-label={savedLabel}
              bind:this={savedPanel}
              style:left="{savedAt.left}px"
              style:bottom="{savedAt.bottom}px"
              style:--bridge="{savedAt.bridge}px"
            >
              <span class="p-saved-scroll" use:scrollbar>
                <span class="p-saved-head">Saved in</span>
                {#each nowSaved.refs as ref (ref.id)}
                  <button class="p-saved-row" title="Open {ref.name}" onclick={() => navigate(ref.id === "liked" ? "liked" : "playlist", ref.id === "liked" ? undefined : ref.id)}>{ref.name}</button>
                {/each}
                {#if inLiked && personalConnected()}
                  <span class="p-saved-sep" aria-hidden="true"></span>
                  <button class="p-saved-row p-saved-remove" disabled={liking} onclick={() => like(false)}>Remove from Liked Songs</button>
                {/if}
              </span>
            </span>
          </span>
        {:else if current.uri?.startsWith("spotify:track:")}
          {#if personalConnected()}
            <button class="p-heart" bind:this={heart} disabled={liking} title="Save to Liked Songs" aria-label="Save to Liked Songs" onclick={() => like(true)}>{@render glassHeart()}</button>
          {:else}
            <span class="p-heart inert" role="img" aria-label="Not in Liked Songs" title="Not in Liked Songs. Liking needs your Spotify developer app, in Settings.">{@render glassHeart()}</span>
          {/if}
        {/if}
        {/if}
        {#if controls.metadata && editIndicator}
          <span class="p-edit-indicator" title={editIndicator.title} aria-label={editIndicator.title}>
            <span class="p-edit-mark" aria-hidden="true"></span>{editIndicator.label}
          </span>
        {/if}
      {:else}
        {#if controls.artwork}<span class="art p-art" aria-hidden="true"></span>{/if}
        {#if controls.metadata}
        <span class="p-meta">
          <span class="p-title">Nothing playing</span>
          <span class="p-artists">Pick something from your library</span>
        </span>
        {/if}
      {/if}
    </div>
    {/if}

    <div class="p-center">
      <div class="transport">
        <button class="ctl" class:on={playback.shuffle} title={playback.shuffle ? "Disable shuffle" : "Enable shuffle"} onclick={() => api.setShuffle(!playback.shuffle).catch(() => {})}>
          <Icon name="shuffle" size={17} />
        </button>
        <button class="ctl" title="Previous" onclick={() => api.previous().catch(() => {})}><Icon name="previous" size={19} /></button>
        <button class="play-btn" title={playback.playing ? "Pause" : "Play"} onclick={togglePlay} disabled={!playback.queue.length}>
          <Icon name={playback.playing ? "pause" : "play"} size={20} />
        </button>
        <button class="ctl" title="Next" onclick={() => api.next().catch(() => {})}><Icon name="next" size={19} /></button>
        <button class="ctl" class:on={playback.repeat !== "off"} title={repeatTitle} onclick={cycleRepeat}>
          <Icon name={playback.repeat === "track" ? "repeat-one" : "repeat"} size={17} />
        </button>
      </div>

      <div class="p-seek">
        <span class="p-time l">{formatTime(pos)}</span>
        <div class="p-seek-slider" title={effectiveEdit ? editTimeline.markerTitle : undefined}>
          <Slider
            min={0}
            max={playback.duration_ms || 0}
            value={pos}
            motion={seekMotion}
            label="Seek"
            step={5000}
            formatValue={formatTime}
            gestureKey={playbackIdentity}
            onCommit={(v) => { dragPos = null; api.seek(v).catch(() => {}); }}
            onDragStart={(v) => (dragPos = v)}
            onDragChange={(v) => (dragPos = v)}
            onDragCancel={() => (dragPos = null)}
          />
          {#if effectiveEdit}
            <span class="p-seek-markers" aria-hidden="true">
              {#if editTimeline.loop && editTimeline.loop.widthPercent > 0}
                <span class="p-loop-band" style:left="{editTimeline.loop.startPercent}%" style:width="{editTimeline.loop.widthPercent}%" title={editTimeline.loop.title}></span>
              {/if}
              {#each editTimeline.seams as seam (seam.percent)}
                <span class="p-cut-seam" style:left="{seam.percent}%" title={seam.title}></span>
              {/each}
            </span>
          {/if}
        </div>
        <span class="p-time r">{formatTime(playback.duration_ms)}</span>
      </div>
    </div>

    <div class="p-right">
      {#if controls.speed && dspOutput}
        <button
          class="p-speed"
          class:on={speedPercent !== 100}
          bind:this={speedButton}
          use:speedWheel
          title="Playback speed — scroll to adjust, double-click to reset"
          aria-label="Playback speed"
          aria-expanded={speedOpen}
          onclick={toggleSpeedMenu}
          ondblclick={() => commitSpeed(100, true)}
          data-widest="{SPEED_WIDEST}×"
        >
          <span>{speedLabel}×</span>
        </button>
        {#if speedOpen}
          <Menu class="speed-menu" anchor={speedButton} placement={speedPlacement} label="Playback speed" onclose={() => (speedOpen = false)}>
            <div class="speed-head"><span class="speed-value">{speedLabel}×</span></div>
            <div class="speed-slider" use:speedWheel>
              <Slider
                min={SPEED_MIN}
                max={SPEED_MAX}
                value={speedPercent}
                label="Playback speed"
                step={SPEED_STEP}
                kind="speed"
                formatValue={(v) => formatSpeed(Math.round(v / SPEED_STEP) * SPEED_STEP) + "×"}
                onDragStart={(v) => commitSpeed(v)}
                onDragChange={(v) => commitSpeed(v)}
                onCommit={(v) => commitSpeed(v, true)}
              />
            </div>
            <div class="speed-presets">
              {#each SPEED_PRESETS as preset}
                <button class="speed-preset" class:on={speedPercent === preset} onclick={() => commitSpeed(preset, true)}>
                  {formatSpeed(preset)}×
                </button>
              {/each}
            </div>
            {#if speedQueue.error}<p class="speed-error" role="status">{speedQueue.error}</p>{/if}
          </Menu>
        {/if}
      {/if}
      <DevicePicker />
      {#if controls.lyrics}
        <button
          class="btn-round p-lyrics"
          class:on={lyricsActive}
          aria-label="Lyrics"
          aria-pressed={lyricsActive}
          disabled={lyricsDisabled}
          title={lyricsTitle}
          onclick={() => togglePanelLyrics(morphLayout)}
        >
          <Icon name="lyrics" size={18} />
        </button>
      {/if}
      <button
        class="btn-round p-panel"
        class:on={nowPlayingShown()}
        aria-pressed={nowPlayingShown()}
        disabled={!nowPlayingPanel.fits}
        title={nowPlayingPanel.fits ? "Now playing details" : "Now playing needs a wider window"}
        onclick={() => toggleNowPlayingPanel(morphLayout)}
      >
        <Icon name="panel" size={18} />
      </button>
      <div class="p-volume" class:no-mute={!controls.mute} bind:this={volumeControl} style:--haze-tone={haze.tone || null}>
        {#if controls.mute}
          <button
            class="btn-round"
            class:on={volumePercent === 0}
            title={volumePercent === 0 ? `Unmute (${restoreVolume}%)` : `Mute (${volumePercent}%)`}
            aria-label={volumePercent === 0 ? `Unmute to ${restoreVolume}%` : "Mute"}
            aria-pressed={volumePercent === 0}
            onclick={toggleMute}
          >
            <Icon name="volume" size={18} />
          </button>
        {/if}
        <Slider
          min={0}
          max={100}
          value={volumePercent}
          label="Volume"
          step={5}
          kind="vol"
          formatValue={(v) => `${Math.round(v)}%`}
          onDragStart={(v) => changeVolume(v)}
          onDragChange={(v) => changeVolume(v)}
          onCommit={(v) => changeVolume(v, true)}
        />
        {#if volumeQueue.error}
          <span class="p-volume-error glass-overlay" role="status">{volumeQueue.error}</span>
        {/if}
      </div>
    </div>
  </div>
  <GlassRim />
</div>

{#if barMenu}
  <Menu at={barMenu.at} returnTo={playerBar} label="Player bar controls" onclose={() => (barMenu = null)}>
    {#each CONTROL_OPTIONS as option (option.key)}
      {#if option.key === "artwork"}<div class="menu-sep" role="separator"></div>{/if}
      <button class="menu-item" role="menuitemcheckbox" aria-checked={controls[option.key]} onclick={() => toggleControl(option.key)}>
        <Icon name={option.icon} size={16} /><span class="menu-label">{option.label}</span>
        <span class="mark control-check">{#if controls[option.key]}<Icon name="check" size={14} />{/if}</span>
      </button>
    {/each}
  </Menu>
{/if}

<style>
  .control-check { width: 14px; height: 14px; }
  .p-volume { position: relative; display: flex; align-items: center; gap: var(--s3); flex: none; }
  .p-volume-error {
    position: absolute; right: 0; bottom: calc(100% + 8px); width: max-content; max-width: 280px;
    padding: var(--s2) var(--s3); border-radius: var(--r2); color: var(--fg-1); font-size: var(--t-12);
  }
  .p-speed {
    position: relative; display: inline-grid; place-items: center; height: 32px; padding: 0 var(--s2);
    border-radius: var(--rf); color: var(--fg-2); font-family: var(--font-number); font-size: var(--t-12);
    font-weight: var(--w-med); font-variant-numeric: tabular-nums; letter-spacing: 0.01em; cursor: pointer;
    transition: color var(--d1) var(--ease), background-color var(--d1) var(--ease);
  }
  .p-speed::before, .p-speed > span { grid-area: 1 / 1; }
  .p-speed::before { content: attr(data-widest); visibility: hidden; }
  .p-speed:hover:not(:disabled), .p-speed[aria-expanded="true"] { color: var(--fg); background: var(--hover-2); }
  .p-speed.on, .p-speed.on:hover:not(:disabled) { color: var(--accent); }
  .p-panel.on, .p-panel.on:hover:not(:disabled) { color: var(--fg); }
  .p-lyrics { position: relative; }
  .p-lyrics.on::after { content: ""; position: absolute; bottom: 1px; left: 50%; margin-left: -1.5px; width: 3px; height: 3px; border-radius: 50%; background: var(--accent); }
  .p-speed.on::after { content: ""; position: absolute; bottom: 1px; left: 50%; margin-left: -1.5px; width: 3px; height: 3px; border-radius: 50%; background: var(--accent); }
  :global(.menu.speed-menu) { padding: var(--s3) var(--s3) var(--s1); width: 280px; border: 0; border-radius: var(--r3); color: var(--fg-1); }
  .speed-slider { display: flex; }
  .speed-error { margin: var(--s2) 0; color: var(--love); font-size: var(--t-11); line-height: 1.4; }
  .p-title-line { display: flex; align-items: baseline; gap: var(--s2); min-width: 0; }
  .p-title-line .p-title { min-width: 0; flex: 1; }
  .p-edit-indicator {
    display: inline-flex; align-items: center; gap: 4px; flex: none; padding: 2px 5px;
    border: 1px solid color-mix(in srgb, var(--gold) 34%, transparent); border-radius: var(--rf);
    background: color-mix(in srgb, var(--gold) 7%, transparent); color: color-mix(in srgb, var(--gold) 78%, var(--fg-1));
    font-family: var(--font-small); font-size: 10px; font-weight: var(--w-semi);
    letter-spacing: 0.04em; line-height: 1.15; white-space: nowrap;
  }
  .p-edit-mark { width: 5px; height: 5px; flex: none; border: 1px solid currentColor; border-radius: 50%; }
  .p-saved { position: relative; display: inline-flex; flex: none; align-items: center; align-self: center; cursor: default; outline: none; }
  .p-saved-trigger { display: grid; place-items: center; width: 32px; height: 32px; border-radius: var(--rf); }
  .p-saved-mark {
    display: inline-flex; align-items: center; justify-content: center; width: 14px; height: 14px; border-radius: var(--rf);
    color: var(--bg-0); background: var(--rose-ink); transition: background var(--d1) var(--ease), box-shadow var(--d1) var(--ease);
  }
  .p-saved:hover .p-saved-mark, :global(:root[data-kbd-nav]) .p-saved:focus-within .p-saved-mark {
    background: color-mix(in srgb, var(--rose-ink) 82%, #ffffff);
    box-shadow: 0 0 0 3px color-mix(in srgb, var(--rose-ink) 22%, transparent);
  }
  .p-saved-panel {
    position: fixed; inset: auto; margin: 0; padding: 0; border: 0; overflow: visible;
    min-width: 200px; max-width: 280px; border-radius: var(--r3);
    transition: opacity var(--d1) var(--ease), transform var(--d1) var(--ease), overlay var(--d1) allow-discrete, display var(--d1) allow-discrete;
  }
  .p-saved-panel:not(:popover-open) { opacity: 0; transform: translateY(4px); }
  @starting-style { .p-saved-panel:popover-open { opacity: 0; transform: translateY(4px); } }
  .p-saved-scroll { display: flex; flex-direction: column; gap: 1px; max-height: 232px; overflow-y: auto; overscroll-behavior: contain; padding: var(--s3); }
  .p-saved-panel::after { content: ""; position: absolute; bottom: calc(var(--bridge, 8px) * -1); left: 0; right: 0; height: var(--bridge, 8px); }
  .p-saved-head { margin-bottom: var(--s2); color: var(--fg-3); font-family: var(--font-small); font-size: 10px; font-weight: var(--w-semi); letter-spacing: 0.08em; text-transform: uppercase; }
  .p-saved-row {
    overflow: hidden; padding: 3px 6px; margin: 0 -6px; border: 0; border-radius: var(--r2); background: none;
    color: var(--fg-1); font: inherit; font-size: var(--t-12); line-height: 1.35; text-align: left;
    text-overflow: ellipsis; white-space: nowrap; cursor: pointer;
    transition: color var(--d1) var(--ease), background-color var(--d1) var(--ease);
  }
  .p-saved-row:hover:not(:disabled) { background: var(--pool), var(--pool-rest); color: var(--fg); }
  .p-heart { display: grid; place-items: center; flex: none; width: 32px; height: 32px; border-radius: var(--rf); --gh-top: rgb(255 255 255 / 0.82); --gh-foot: rgb(255 255 255 / 0.34); }
  .p-heart.inert { cursor: default; }
  button.p-heart:hover:not(:disabled), :global(:root[data-kbd-nav]) button.p-heart:focus-visible { --gh-top: color-mix(in srgb, var(--rose-ink) 55%, #ffffff); --gh-foot: color-mix(in srgb, var(--rose-ink) 70%, transparent); }
  button.p-heart:active:not(:disabled) .glass-heart { transform: scale(0.92); }
  button.p-heart:disabled { opacity: 0.5; }
  .glass-heart { display: block; overflow: visible; transition: transform var(--d1) var(--ease); }
  .gh-top { stop-color: var(--gh-top); transition: stop-color var(--d1) var(--ease); }
  .gh-foot { stop-color: var(--gh-foot); transition: stop-color var(--d1) var(--ease); }
  .gh-edge { fill: none; stroke: rgb(0 0 0 / 0.32); stroke-width: 3.2; stroke-linejoin: round; }
  .gh-light { fill: none; stroke-width: 1.7; stroke-linejoin: round; }
  .p-saved-sep { height: 1px; margin: var(--s2) 0 var(--s1); background: rgba(255, 255, 255, 0.08); }
  .p-saved-row.p-saved-remove { color: var(--fg-2); }
  .p-saved-row.p-saved-remove:hover:not(:disabled) { color: var(--fg); }
  .p-seek-slider { position: relative; display: flex; align-items: center; flex: 1; min-width: 0; height: 12px; }
  .p-seek-markers { position: absolute; inset: 0; z-index: 2; pointer-events: none; }
  .p-loop-band { position: absolute; top: 50%; height: 8px; transform: translateY(-50%); border: 1px solid color-mix(in srgb, var(--gold) 48%, transparent); border-radius: var(--rf); background: color-mix(in srgb, var(--gold) 20%, transparent); }
  .p-cut-seam { position: absolute; top: 50%; width: 1px; height: 12px; transform: translate(-50%, -50%); background: color-mix(in srgb, var(--gold) 82%, var(--fg)); box-shadow: 0 0 0 1px color-mix(in srgb, var(--bg-0) 75%, transparent); }
  .speed-head { display: flex; align-items: baseline; justify-content: space-between; gap: var(--s3); margin-bottom: var(--s2); }
  .speed-value { font-size: var(--t-15); font-variant-numeric: tabular-nums; }
  .speed-presets { display: flex; gap: 2px; margin: var(--s2) calc(var(--s2) * -1) 0; }
  .speed-preset { flex: 1; height: 36px; border-radius: var(--r2); color: var(--fg-1); font-size: var(--t-12); font-variant-numeric: tabular-nums; transition: background-color var(--d1) var(--ease), color var(--d1) var(--ease); }
  .speed-preset:hover, :global(:root[data-kbd-nav]) .speed-preset:focus-visible { background: rgba(255, 255, 255, 0.08); color: var(--fg); box-shadow: none; }
  .speed-preset.on { color: var(--accent); }
</style>
