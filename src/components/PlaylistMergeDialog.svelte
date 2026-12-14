<script>
  import { untrack } from "svelte";
  import { api, isWritablePlaylist, presentation, promotePlaylist } from "../lib/state.svelte.js";
  import { planPlaylistMerge } from "../lib/playlist-merge.js";
  import { modalDialog } from "./modal-dialog.js";
  import Cover from "./Cover.svelte";
  import Icon from "./Icon.svelte";

  let { source, target, onComplete, onCancel } = $props();

  let loading = $state(true);
  let loadError = $state("");
  let plan = $state.raw(null);
  let busy = $state(false);
  let writeError = $state("");
  let addedOffset = $state(0);
  let loadNonce = $state(0);

  let cancelButton = $state(null);
  let confirmButton = $state(null);
  let doneButton = $state(null);

  const titleId = "merge-dialog-title";
  const messageId = "merge-dialog-message";

  const plural = (count, singular, pluralWord) => `${count} ${count === 1 ? singular : pluralWord}`;

  const notes = $derived.by(() => {
    if (!plan) return [];
    const out = [];
    if (plan.duplicateInTarget > 0) {
      out.push(`${plural(plan.duplicateInTarget, "song", "songs")} already in “${target.name}” will be skipped.`);
    }
    if (plan.duplicateInSource > 0) {
      out.push(`${plural(plan.duplicateInSource, "duplicate copy", "duplicate copies")} in “${source.name}” will only be added once.`);
    }
    if (plan.skippedUnavailable > 0 && (plan.urisToAdd.length > 0 || plan.duplicateInTarget > 0)) {
      out.push(`${plural(plan.skippedUnavailable, "unavailable or non-song entry", "unavailable or non-song entries")} will be skipped.`);
    }
    return out;
  });

  const remainingCount = $derived(plan ? Math.max(0, plan.urisToAdd.length - addedOffset) : 0);

  let mounted = true;
  $effect(() => () => { mounted = false; });

  async function loadCompletePlaylist(id, signal) {
    const fresh = await api.refreshPlaylist(id, signal);
    if (signal.aborted) return null;
    if (fresh && Array.isArray(fresh.tracks) && fresh.rows_complete === true) return fresh;
    throw new Error("Could not load the full song list for this playlist.");
  }

  $effect(() => {
    const sourceId = source?.id;
    const targetId = target?.id;
    loadNonce;
    if (!sourceId || !targetId || sourceId === targetId) return;

    const controller = new AbortController();
    untrack(() => {
      loading = true;
      loadError = "";
      writeError = "";
      plan = null;
      addedOffset = 0;
    });

    (async () => {
      try {
        const [sourcePage, targetPage] = await Promise.all([
          loadCompletePlaylist(sourceId, controller.signal),
          loadCompletePlaylist(targetId, controller.signal),
        ]);
        if (controller.signal.aborted || !sourcePage || !targetPage) return;
        plan = planPlaylistMerge(sourcePage.tracks, targetPage.tracks);
        loading = false;
        queueMicrotask(() => {
          if (controller.signal.aborted || !mounted) return;
          if (plan?.urisToAdd.length > 0) confirmButton?.focus();
          else doneButton?.focus();
        });
      } catch (cause) {
        if (controller.signal.aborted) return;
        loadError = cause instanceof Error ? cause.message : String(cause || "Could not load playlist songs.");
        loading = false;
      }
    })();

    return () => controller.abort();
  });

  function cancel() {
    if (!busy) onCancel?.();
  }

  function retryLoad() {
    if (loading || busy) return;
    loadNonce += 1;
  }

  async function confirmAdd() {
    if (busy || loading || !plan || remainingCount === 0) return;
    if (presentation.name) {
      writeError = "Playlists cannot be edited in presentation mode.";
      return;
    }
    if (!isWritablePlaylist(target) || source?.id === target?.id) {
      writeError = "This playlist cannot be modified.";
      return;
    }
    busy = true;
    writeError = "";
    try {
      const uris = plan.urisToAdd;
      for (let i = addedOffset; i < uris.length; i += 100) {
        await api.addPlaylistTracks(target.id, uris.slice(i, i + 100));
        if (!mounted) return;
        addedOffset = Math.min(uris.length, i + 100);
      }
      promotePlaylist(target.id);
      api.touchPlaylistActivity(target.id).catch(() => {});
      onComplete?.(target.id, uris.length);
    } catch (cause) {
      if (!mounted) return;
      writeError = cause instanceof Error ? cause.message : String(cause || `Could not add songs to “${target.name}”.`);
      busy = false;
    }
  }
</script>

<dialog
  class="confirm-dialog merge-dialog glass-overlay"
  use:modalDialog={{ open: true, busy, onClose: cancel, focus: () => cancelButton?.focus() }}
  aria-labelledby={titleId}
  aria-describedby={messageId}
  aria-busy={loading || busy}
>
  <div class="merge-sheet">
    <div class="merge-pair" aria-hidden="true">
      <div class="merge-pl">
        <Cover src={source.cover_url} srcs={source.cover_urls ?? []} id={source.id} name={source.name} size={28} />
        <span class="merge-pl-name">{source.name}</span>
      </div>
      <span class="merge-arrow"><Icon name="forward" size={14} /></span>
      <div class="merge-pl merge-pl-target">
        <Cover src={target.cover_url} srcs={target.cover_urls ?? []} id={target.id} name={target.name} size={28} />
        <span class="merge-pl-name">{target.name}</span>
      </div>
    </div>

    <div class="dialog-copy">
      <h2 id={titleId}>Add songs to “{target.name}”?</h2>

      {#if loading}
        <div class="merge-loading" id={messageId} role="status">
          <span class="skeleton line merge-sk-a"></span>
          <span class="skeleton line merge-sk-b"></span>
          <p class="merge-status">Checking songs for duplicates…</p>
        </div>
      {:else if loadError}
        <p id={messageId} class="dialog-error" role="alert">{loadError}</p>
      {:else if plan && plan.urisToAdd.length > 0}
        <p id={messageId}>
          Add {plural(plan.urisToAdd.length, "new song", "new songs")} from “{source.name}” to “{target.name}”.
        </p>
        {#if notes.length > 0}
          <ul class="merge-notes">
            {#each notes as note (note)}
              <li><span class="merge-dot" aria-hidden="true"></span><span>{note}</span></li>
            {/each}
          </ul>
        {/if}
        {#if writeError}
          <p class="dialog-error" role="alert">
            {#if addedOffset > 0}
              Added {addedOffset} of {plan.urisToAdd.length} songs before an error occurred. {writeError}
            {:else}
              {writeError}
            {/if}
          </p>
        {/if}
      {:else if plan}
        <p id={messageId}>
          {#if plan.duplicateInTarget > 0}
            All songs from “{source.name}” are already in “{target.name}”.
          {:else}
            “{source.name}” has no playable songs to add.
          {/if}
        </p>
        {#if notes.length > 0 && plan.duplicateInTarget > 0}
          <ul class="merge-notes">
            {#each notes as note (note)}
              <li><span class="merge-dot" aria-hidden="true"></span><span>{note}</span></li>
            {/each}
          </ul>
        {/if}
      {/if}
    </div>

    <div class="dialog-actions">
      {#if loading}
        <button class="pill" bind:this={cancelButton} onclick={cancel}>Cancel</button>
      {:else if loadError}
        <button class="pill" bind:this={cancelButton} onclick={cancel}>Cancel</button>
        <button class="pill glass" onclick={retryLoad}>Retry</button>
      {:else if plan && plan.urisToAdd.length > 0}
        <button class="pill" bind:this={cancelButton} disabled={busy} onclick={cancel}>Cancel</button>
        <button class="pill glass" bind:this={confirmButton} disabled={busy} onclick={confirmAdd}>
          {#if busy}
            Adding…
          {:else if addedOffset > 0}
            Retry {plural(remainingCount, "remaining song", "remaining songs")}
          {:else}
            Add {plural(plan.urisToAdd.length, "song", "songs")}
          {/if}
        </button>
      {:else}
        <button class="pill glass" bind:this={doneButton} onclick={cancel}>Done</button>
      {/if}
    </div>
  </div>
</dialog>

<style>
  .merge-dialog {
    width: min(448px, calc(100vw - var(--s8)));
  }
  .merge-sheet {
    position: relative;
    padding: var(--s6);
  }
  .merge-sheet::before {
    content: "";
    position: absolute;
    inset: 0 0 auto;
    height: 1px;
    z-index: 2;
    background: linear-gradient(
      90deg,
      rgba(255, 255, 255, 0.36),
      color-mix(in srgb, var(--rose) 38%, rgba(255, 255, 255, 0.18)) 52%,
      transparent
    );
  }
  .merge-pair {
    display: grid;
    grid-template-columns: minmax(0, 1fr) auto minmax(0, 1fr);
    align-items: center;
    gap: var(--s2);
    margin-bottom: var(--s5);
    padding: 8px 10px;
    border-radius: var(--r3);
    background: linear-gradient(180deg, rgba(255, 255, 255, 0.08), rgba(255, 255, 255, 0.028));
    box-shadow:
      inset 0 0 0 1px rgba(255, 255, 255, 0.11),
      inset 0 1px 0 rgba(255, 255, 255, 0.16),
      0 6px 18px -8px rgba(0, 0, 0, 0.45);
  }
  .merge-pl {
    display: flex;
    align-items: center;
    gap: var(--s2);
    min-width: 0;
  }
  .merge-pl :global(.art) {
    width: 28px;
    height: 28px;
    border-radius: var(--r1);
    flex: none;
    box-shadow: 0 2px 8px -2px rgba(0, 0, 0, 0.55);
  }
  .merge-pl-name {
    min-width: 0;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
    font-size: var(--t-12);
    font-weight: var(--w-med);
    color: var(--fg-1);
  }
  .merge-pl-target .merge-pl-name {
    color: var(--fg);
  }
  .merge-arrow {
    display: grid;
    place-items: center;
    width: 24px;
    height: 24px;
    border-radius: var(--rf);
    background: linear-gradient(180deg, rgba(255, 255, 255, 0.14), rgba(255, 255, 255, 0.05));
    box-shadow:
      inset 0 0 0 1px rgba(255, 255, 255, 0.18),
      inset 0 1px 0 rgba(255, 255, 255, 0.24);
    color: var(--fg-1);
    flex: none;
  }
  .merge-loading {
    margin-top: var(--s3);
  }
  .merge-sk-a {
    width: 82%;
    height: 11px;
    margin-bottom: var(--s2);
  }
  .merge-sk-b {
    width: 58%;
    height: 10px;
    margin-bottom: var(--s3);
  }
  .merge-status {
    color: var(--fg-2);
    font-family: var(--font-small);
    font-size: var(--t-12);
  }
  .merge-notes {
    display: flex;
    flex-direction: column;
    gap: 7px;
    margin: var(--s4) 0 0;
    padding: 10px 12px;
    list-style: none;
    border-radius: var(--r3);
    background: linear-gradient(180deg, rgba(255, 255, 255, 0.055), rgba(255, 255, 255, 0.022));
    box-shadow:
      inset 0 0 0 1px rgba(255, 255, 255, 0.09),
      inset 0 1px 0 rgba(255, 255, 255, 0.12);
  }
  .merge-notes li {
    display: flex;
    align-items: baseline;
    gap: var(--s2);
    color: var(--fg-1);
    font-family: var(--font-small);
    font-size: var(--t-12);
    line-height: 1.45;
  }
  .merge-dot {
    width: 5px;
    height: 5px;
    border-radius: 50%;
    flex: none;
    background: rgba(255, 255, 255, 0.56);
    box-shadow: 0 0 6px rgba(255, 255, 255, 0.22);
    transform: translateY(-1px);
  }
</style>
