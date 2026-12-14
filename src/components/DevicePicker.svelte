<script>
  import { untrack } from "svelte";
  import { personalApi, personalDevicesActive } from "../lib/personal.svelte.js";
  import { api, appSettings, playback, presentation, settingsState } from "../lib/state.svelte.js";
  import Icon from "./Icon.svelte";
  import Menu from "./Menu.svelte";

  // Discovery is demand-only; selected-output sync belongs to the native
  // playback router and remains active when this menu closes.
  let open = $state(false);
  let button = $state(null);
  let devices = $state([]);
  let localDevices = $state([]);
  let localLoaded = $state(false);
  let loading = $state(false);
  let localLoading = $state(false);
  let error = $state("");
  let discoveryError = $state("");
  let transferring = $state("");
  let switchingLocal = $state("");
  let generation = 0;
  let localGeneration = 0;

  const active = $derived(personalDevicesActive());
  const remote = $derived(playback.output_device_id);
  const remoteName = $derived(playback.output_device_name);
  const soloistActive = $derived(appSettings.playback_backend === "soloist");
  const pinnedLocal = $derived(appSettings.audio_output_device || "");
  const hasLocalChoice = $derived(!soloistActive && (localDevices.length > 1 || !!pinnedLocal));
  const showButton = $derived(active || !!remote || hasLocalChoice);
  const localOnly = $derived(!active && !remote);
  const anyLoading = $derived(loading || localLoading);

  const localRows = $derived.by(() => {
    const rows = [{ id: "", name: "System default", is_default: false, disconnected: false }];
    const seen = new Set([""]);
    for (const d of localDevices) {
      if (!d?.id || seen.has(d.id)) continue;
      seen.add(d.id);
      rows.push({ id: d.id, name: d.name, is_default: !!d.is_default, disconnected: false });
    }
    if (pinnedLocal && !seen.has(pinnedLocal)) {
      rows.push({
        id: pinnedLocal,
        name: pinnedLocal,
        is_default: false,
        disconnected: localLoaded,
      });
    }
    return rows;
  });

  // Single lightweight probe when Built-in engine is active and the button is not
  // already shown for Connect/pinned output, so single-output machines stay uncluttered
  // without any background polling or wasted startup enumeration.
  $effect(() => {
    if (!settingsState.loaded) return;
    if (soloistActive) {
      localDevices = [];
      localLoaded = false;
      return;
    }
    if (active || !!remote || !!pinnedLocal || localLoaded) return;
    untrack(() => { refreshLocal(); });
  });

  $effect(() => {
    if (showButton) return;
    dismiss();
    devices = [];
  });

  async function refreshConnect() {
    if (!open || loading || !personalDevicesActive()) return;
    const current = generation;
    loading = true;
    error = "";
    discoveryError = "";
    try {
      const result = await personalApi.devices();
      if (current !== generation) return;
      devices = result.devices;
      discoveryError = result.discovery_error ?? "";
    } catch (reason) {
      if (current === generation) error = String(reason);
    } finally {
      if (current === generation) loading = false;
    }
  }

  async function refreshLocal() {
    if (soloistActive || localLoading) return;
    const current = ++localGeneration;
    localLoading = true;
    try {
      const list = await api.listAudioOutputDevices();
      if (current !== localGeneration) return;
      localDevices = Array.isArray(list) ? list : [];
      localLoaded = true;
    } catch (reason) {
      if (current === localGeneration && open && localOnly) {
        error = String(reason);
      }
    } finally {
      if (current === localGeneration) localLoading = false;
    }
  }

  function refreshAll() {
    error = "";
    if (active) refreshConnect();
    if (!soloistActive) refreshLocal();
  }

  function toggle() {
    open = !open;
    if (open) refreshAll();
  }

  function dismiss() {
    open = false;
    generation++;
    loading = false;
    transferring = "";
    switchingLocal = "";
  }

  async function select(device = null) {
    if ((device && (!device.id || device.is_restricted)) || transferring || switchingLocal) return;
    const current = generation;
    transferring = device?.id ?? "local";
    error = "";
    try {
      await api.selectOutput(device?.id ?? null);
      if (current === generation && device) await refreshConnect();
    } catch (reason) {
      if (current === generation) error = String(reason);
    } finally {
      if (current === generation) transferring = "";
    }
  }

  async function selectLocal(deviceId) {
    const next = deviceId || "";
    if (soloistActive || !!presentation.name || switchingLocal || transferring || next === pinnedLocal) return;
    const current = generation;
    switchingLocal = next || "__default__";
    error = "";
    try {
      await api.setAudioOutputDevice(next || null);
    } catch (reason) {
      if (current === generation) error = String(reason);
    } finally {
      if (current === generation) switchingLocal = "";
    }
  }

  /* Spotify names a device's kind in CamelCase ("CastVideo", "GameConsole");
     folded to letters, each maps to a glyph and a word a person would use. */
  const KINDS = {
    computer: ["computer", "Computer"],
    smartphone: ["phone", "Phone"],
    tablet: ["tablet", "Tablet"],
    speaker: ["speaker", "Speaker"],
    avr: ["speaker", "Receiver"],
    audiodongle: ["cast", "Audio dongle"],
    castaudio: ["cast", "Cast"],
    castvideo: ["cast", "Cast"],
    tv: ["tv", "TV"],
    stb: ["tv", "Set-top box"],
    gameconsole: ["tv", "Console"],
    automobile: ["speaker", "Car"],
  };
  const kind = (type) => KINDS[String(type ?? "").toLowerCase().replace(/[^a-z]/g, "")] ?? ["speaker", ""];

  const buttonTitle = $derived(
    remote
      ? `Playing on ${remoteName}`
      : !soloistActive && pinnedLocal
        ? `Audio output: ${pinnedLocal}`
        : active
          ? "Playing on this computer"
          : "Audio output: System default",
  );
</script>

{#snippet row(device, glyph, label, selected, busy, unusable, title, onclick)}
  <button
    class="menu-item device-row"
    class:selected
    role="menuitemradio"
    aria-checked={selected}
    aria-busy={busy}
    disabled={unusable || !!transferring || !!switchingLocal}
    {title}
    {onclick}
  >
    <Icon name={glyph} size={16} />
    <span class="device-name">{device}</span>
    <span class="device-kind">{busy ? "Switching…" : label}</span>
    <span class="device-state">{#if selected}<Icon name="check" size={14} />{/if}</span>
  </button>
{/snippet}

{#if showButton}
  <button
    class="btn-round device-btn"
    class:on={!!remote}
    bind:this={button}
    title={buttonTitle}
    aria-label={localOnly ? "Audio output" : "Devices and audio output"}
    aria-haspopup="menu"
    aria-expanded={open}
    onclick={toggle}
  >
    <Icon name="devices" size={18} />
  </button>
  {#if open}
    <Menu
      anchor={button}
      side="above"
      align="end"
      label={localOnly ? "Audio output" : "Devices and audio output"}
      class="device-menu"
      onclose={dismiss}
    >
      {#snippet children()}
        <div class="device-head">
          <span
            class="device-title"
            title={localOnly
              ? "Choose which local audio output Spotifine uses (built-in engine)."
              : "Spotify devices play the original audio: speed and song edits apply only on this computer."}
          >
            {localOnly ? "Audio output" : "Devices"}
          </span>
          <button
            class="btn-round device-refresh"
            class:spinning={anyLoading}
            title={localOnly ? "Refresh audio outputs" : "Refresh devices"}
            aria-label={localOnly ? "Refresh audio outputs" : "Refresh devices"}
            disabled={anyLoading || (!active && soloistActive)}
            onclick={refreshAll}
          >
            <Icon name="refresh" size={15} />
          </button>
        </div>

        {#if !localOnly}
          {@render row(
            "This computer", "computer", "", !remote, transferring === "local", false,
            remote ? "Bring playback back here, paused" : "Spotifine is playing here",
            () => select(),
          )}
          {#if devices.length}
            <div class="menu-sep" role="separator"></div>
          {/if}
          {#each devices as device (device.id ?? device.name)}
            {@const [glyph, label] = kind(device.type)}
            {@render row(
              device.name, glyph, label, remote === device.id, transferring === device.id,
              !active || !device.id || device.is_restricted,
              device.is_restricted ? `${device.name} can't be controlled` : remote === device.id ? `Spotifine is playing on ${device.name}` : `Play on ${device.name}`,
              () => select(device),
            )}
          {/each}
          {#if !devices.length && !error}
            <p class="device-note">{loading ? "Looking for devices…" : "No other devices found"}</p>
          {/if}
        {/if}

        {#if !remote && hasLocalChoice}
          {#if !localOnly}
            <div class="menu-sep" role="separator"></div>
            <div class="device-subhead">This computer — Output</div>
          {/if}
          {#each localRows as output (output.id)}
            {@const selected = pinnedLocal === output.id}
            {@const busy = switchingLocal === (output.id || "__default__")}
            {@const badge = output.disconnected ? "Disconnected" : output.is_default ? "Default" : ""}
            {@render row(
              output.name,
              output.id ? "speaker" : "computer",
              badge,
              selected,
              busy,
              !!presentation.name,
              output.disconnected
                ? `${output.name} is currently disconnected (using system default)`
                : output.id
                  ? `Play through ${output.name}`
                  : "Follow your system's default audio output",
              () => selectLocal(output.id),
            )}
          {/each}
        {/if}

        {#if discoveryError}
          <p class="device-error" role="alert" title={discoveryError}>Local discovery: {discoveryError}</p>
        {/if}
        {#if error || (remote && playback.error)}
          <p class="device-error" role="alert" title={error || playback.error}>{error || playback.error}</p>
        {/if}
      {/snippet}
    </Menu>
  {/if}
{/if}

<style>
  /* Playing elsewhere is a state the bar keeps showing: the glyph in foam and
     the dot every other "on" control in the bar wears. */
  .device-btn { position: relative; }
  .device-btn.on::after {
    content: ""; position: absolute; bottom: 1px; left: 50%; margin-left: -1.5px;
    width: 3px; height: 3px; border-radius: 50%; background: var(--accent);
  }

  /* A device list, not a form: a caps label with its one action, then the
     rows — this computer first, the account's other devices under a
     hairline. A row is the menu's item with a device glyph in the leading
     column, the name, and the kind in quiet small type at the end. */
  :global(.menu.device-menu) { width: 280px; }
  .device-head {
    display: flex; align-items: center; justify-content: space-between;
    height: 32px; padding: 0 0 0 var(--s3); margin-bottom: 2px;
  }
  .device-title,
  .device-subhead {
    font-family: var(--font-small); font-size: var(--t-caps); font-weight: var(--w-semi);
    letter-spacing: var(--track-caps); text-transform: uppercase; color: var(--label);
    cursor: default;
  }
  .device-subhead {
    padding: var(--s1) var(--s3) var(--s1);
  }
  .device-refresh { width: 28px; height: 28px; }
  .device-refresh:disabled { opacity: 1; color: var(--fg-3); }
  /* Turns only while a lookup is in flight, so it costs nothing at rest. */
  .device-refresh.spinning :global(.icon) { animation: device-spin 0.9s linear infinite; }
  @keyframes device-spin { to { transform: rotate(360deg); } }

  .device-row { height: 36px; }
  .device-name { min-width: 0; overflow: hidden; text-overflow: ellipsis; }
  .device-kind {
    flex: none; margin-left: auto; color: var(--fg-3);
    font-family: var(--font-small); font-size: var(--t-11);
  }
  .device-state { display: grid; place-items: center; width: 14px; flex: none; margin-left: calc(var(--s2) - var(--s3)); color: var(--accent); }
  /* Where Spotifine plays now is foam, glyph and name, with a check at the
     end: the one row that says "here". */
  .device-row.selected { color: var(--accent); }
  .device-row.selected > :global(.icon:first-child) { color: var(--accent); }
  .device-row:disabled:not([aria-busy="true"]) { opacity: 0.45; }
  .device-row[aria-busy="true"] { opacity: 1; }
  .device-row[aria-busy="true"] .device-kind { color: var(--fg-2); }

  .device-note {
    margin: 0; padding: var(--s2) var(--s3) var(--s1) calc(var(--s3) + 16px + var(--s3));
    color: var(--fg-3); font-family: var(--font-small); font-size: var(--t-11);
  }
  /* One line; the whole text is on the tooltip. */
  .device-error {
    margin: var(--s1) 0 var(--s1); padding: 0 var(--s3);
    color: var(--love); font-family: var(--font-small); font-size: var(--t-11); line-height: 1.4;
    overflow: hidden; text-overflow: ellipsis; white-space: nowrap;
  }
</style>
