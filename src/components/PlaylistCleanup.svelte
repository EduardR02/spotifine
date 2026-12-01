<script>
  import Cover from "./Cover.svelte";
  import Icon from "./Icon.svelte";
  import Select from "./Select.svelte";
  import { modalDialog } from "./modal-dialog.js";
  import { scrollbar } from "../lib/scrollbar.js";
  import { api } from "../lib/state.svelte.js";
  import { formatTime } from "../lib/time.js";
  import {
    addedCutoff, cleanupChoices, filterCleanupChoices, cleanupDuration, cleanupMatches, cleanupSelection,
    cleanupRemovalUris, parseLocalDate, ruleLabel,
  } from "../lib/playlist-cleanup.js";

  const GROUPINGS = [
    { value: "all", label: "all rules (AND)" },
    { value: "any", label: "any rule (OR)" },
  ];
  const FIELDS = [
    { value: "artist", label: "Artist" },
    { value: "album", label: "Album" },
    { value: "song", label: "Song title" },
    { value: "duration", label: "Duration" },
    { value: "added-before", label: "Added before" },
    { value: "added-after", label: "Added after" },
    { value: "older", label: "Older than" },
    { value: "unavailable", label: "No longer playable" },
  ];
  const IDENTITY_MATCHES = [{ value: "is", label: "is" }, { value: "is-not", label: "is not" }];
  const TEXT_MATCHES = [
    { value: "contains", label: "Contains text" },
    { value: "not-contains", label: "Doesn't contain" },
    { value: "words", label: "Whole words" },
    { value: "not-words", label: "No whole words" },
  ];
  const DURATION_MATCHES = [{ value: "shorter", label: "Shorter than" }, { value: "longer", label: "Longer than" }];
  const AGE_UNITS = [
    { value: "days", label: "days" }, { value: "weeks", label: "weeks" },
    { value: "months", label: "months" }, { value: "years", label: "years" },
  ];
  const FIELD_HELP = {
    artist: "Select a suggestion, or use ↑ / ↓ and Enter. All suggestions come from this playlist.",
    album: "Select a suggestion, or use ↑ / ↓ and Enter. All suggestions come from this playlist.",
    song: "Text is case-insensitive and literal. Whole words matches “live”, not “alive”.",
    duration: "Duration comparisons are strict. Songs with unknown duration do not match.",
    "added-before": "Local midnight of that date, strictly: a song added at that instant does not match. Entries with no added date never match.",
    "added-after": "Local midnight of that date, strictly: a song added at that instant does not match. Entries with no added date never match.",
    older: "Counted back from today on the calendar, so a month is a calendar month and not 30 days. Entries with no added date never match.",
    unavailable: "Entries Spotify reports as no longer playable on this account. A network or device failure is not this.",
  };
  const SUGGESTION_ROOM = 200;
  const SUGGESTION_MIN = 120;
  const SUGGESTION_LIMIT = 50;
  const PREVIEW_PAGE_SIZE = 100;

  let { playlist, onClose } = $props();
  let firstInput = $state(null);
  let source = $state.raw(null);
  let rules = $state([]);
  let grouping = $state("all");
  let field = $state("artist");
  let query = $state("");
  let identityOperator = $state("is");
  let textOperator = $state("contains");
  let durationOperator = $state("shorter");
  let dateValue = $state("");
  let amount = $state(1);
  let unit = $state("months");
  let keptUris = $state.raw(new Set());
  let activeChoice = $state(-1);
  let suggestionsOpen = $state(false);
  let suggestionsUp = $state(false);
  let suggestionsRoom = $state(SUGGESTION_ROOM);
  let reviewing = $state(false);
  let busy = $state(false);
  let reloading = $state(false);
  let error = $state("");
  let draftError = $state("");
  let removed = $state(null);
  let nextRule = 0;
  let previewPage = $state(0);

  const playlistMoved = () =>
    !!source && (playlist?.snapshot_id !== source.snapshot_id || playlist?.tracks_total !== source.tracks_total);
  const stale = $derived(playlistMoved());
  const tracks = $derived(source?.tracks ?? []);
  const choices = $derived(field === "artist" || field === "album" ? cleanupChoices(tracks, field) : []);
  const suggestionMatches = $derived(filterCleanupChoices(choices, query));
  const suggestions = $derived(suggestionMatches.slice(0, SUGGESTION_LIMIT));
  const matching = $derived(cleanupMatches(tracks, rules, grouping));
  const preview = $derived(cleanupSelection(matching, keptUris));
  const pageCount = $derived(Math.max(1, Math.ceil(matching.rows.length / PREVIEW_PAGE_SIZE)));
  const page = $derived(Math.min(previewPage, pageCount - 1));
  const pageRows = $derived(matching.rows.slice(page * PREVIEW_PAGE_SIZE, (page + 1) * PREVIEW_PAGE_SIZE));
  const frozen = $derived(reviewing || busy || removed !== null || stale);
  const locked = $derived(busy || removed !== null || stale);
  const ready = $derived(rules.length > 0 && preview.removalCount > 0 && !stale && !!source?.snapshot_id);

  const notes = $derived.by(() => {
    const out = [];
    const plural = (n, s, p) => `${n} ${n === 1 ? s : p}`;
    if (preview.duplicateCount) out.push({ warn: true, text: `Includes ${plural(preview.duplicateCount, "duplicate entry", "duplicate entries")}. Every copy of each song still going is removed from this playlist with it.` });
    if (preview.extraCount) out.push({ warn: true, text: `${plural(preview.extraCount, "entry has", "entries have")} different details but is another copy of a song being removed. These are marked below and will also be removed.` });
    if (preview.undatedCount) out.push({ warn: false, text: `${plural(preview.undatedCount, "entry has", "entries have")} no added date, and the added-date rules cannot match ${preview.undatedCount === 1 ? "it" : "them"}. ${preview.undatedCount === 1 ? "It is" : "They are"} left out of this preview.` });
    if (preview.missingCount) out.push({ warn: false, text: `${plural(preview.missingCount, "matching entry has", "matching entries have")} no Spotify URI and cannot be removed. They are not included in the removal count.` });
    return out;
  });

  $effect(() => {
    if (preview.keptCount !== keptUris.size) keptUris = new Set([...keptUris].filter((uri) => matching.candidates.has(uri)));
  });
  $effect.pre(() => { if (!source) useLatest(); });

  function useLatest() {
    source = playlist;
    reviewing = false;
    error = "";
    previewPage = 0;
    suggestionsOpen = false;
    activeChoice = -1;
  }

  const close = () => { if (!busy) onClose?.(); };
  function handleDialogClose() {
    if (suggestionsOpen) suggestionsOpen = false;
    else if (reviewing && !busy) reviewing = false;
    else close();
  }

  function changeField(value) {
    field = value;
    query = "";
    draftError = "";
    activeChoice = -1;
    suggestionsOpen = false;
  }

  function openSuggestions() {
    if ((field !== "artist" && field !== "album") || suggestionsOpen) return;
    let up = false, room = SUGGESTION_ROOM;
    const wrap = firstInput?.closest(".cleanup-input-wrap");
    const body = wrap?.closest(".cleanup-body");
    if (wrap && body) {
      const wr = wrap.getBoundingClientRect(), br = body.getBoundingClientRect();
      const below = br.bottom - parseFloat(getComputedStyle(body).paddingBottom) - wr.bottom;
      const above = wr.top - br.top;
      up = below < SUGGESTION_ROOM && above > below;
      room = Math.max(SUGGESTION_MIN, Math.min(SUGGESTION_ROOM, (up ? above : below) - 4));
    }
    suggestionsUp = up;
    suggestionsRoom = room;
    suggestionsOpen = true;
  }

  function draftRule(choice) {
    if (field === "artist" || field === "album") {
      if (!choice) { draftError = "Choose a suggestion from this playlist."; return null; }
      return { field, operator: identityOperator, choice };
    }
    if (field === "song") {
      const text = query.trim();
      if (!text) { draftError = "Enter some song title text first."; return null; }
      return { field, text, operator: textOperator };
    }
    if (field === "duration") {
      const duration = cleanupDuration(query);
      if (duration === null) { draftError = "Enter a positive duration, such as 3:30 or 210 seconds."; return null; }
      return { field, duration, operator: durationOperator };
    }
    if (field === "older") {
      if (!Number.isSafeInteger(amount) || amount < 1) { draftError = "Enter a whole number of days, weeks, months or years."; return null; }
      return { field, amount, unit, before: addedCutoff(amount, unit) };
    }
    if (field === "added-before" || field === "added-after") {
      const date = parseLocalDate(dateValue);
      if (date === null) { draftError = "Pick a date, or type it as YYYY-MM-DD."; return null; }
      return { field, date };
    }
    return { field };
  }

  function sameRule(a, b) {
    if (a.field !== b.field) return false;
    if (a.field === "artist" || a.field === "album") return a.operator === b.operator && a.choice.key === b.choice.key;
    if (a.field === "song") return a.operator === b.operator && a.text === b.text;
    if (a.field === "duration") return a.operator === b.operator && a.duration === b.duration;
    if (a.field === "older") return a.amount === b.amount && a.unit === b.unit;
    return a.field === "unavailable" || a.date === b.date;
  }

  function addRule(choice = null) {
    if (frozen) return;
    draftError = "";
    const drafted = draftRule(choice);
    if (!drafted) return;
    const rule = { ...drafted, label: ruleLabel(drafted) };
    if (!rules.some((e) => sameRule(e, rule))) rules = [...rules, { ...rule, id: nextRule++ }];
    previewPage = 0;
    query = "";
    suggestionsOpen = false;
    activeChoice = -1;
    queueMicrotask(() => firstInput?.focus());
  }

  function toggleKept(uri) {
    if (locked || !uri) return;
    const next = new Set(keptUris);
    if (next.has(uri)) next.delete(uri); else next.add(uri);
    keptUris = next;
  }

  function suggestionKey(event) {
    if (field !== "artist" && field !== "album") return;
    if (event.key === "Escape" && suggestionsOpen) { event.preventDefault(); event.stopPropagation(); suggestionsOpen = false; return; }
    if (event.key === "ArrowDown" || event.key === "ArrowUp") {
      event.preventDefault();
      suggestionsOpen = true;
      if (!suggestions.length) return;
      activeChoice = event.key === "ArrowDown"
        ? (activeChoice + 1) % suggestions.length
        : (activeChoice < 0 ? suggestions.length - 1 : (activeChoice - 1 + suggestions.length) % suggestions.length);
      queueMicrotask(() => document.getElementById(`cleanup-choice-${activeChoice}`)?.scrollIntoView({ block: "nearest" }));
    } else if (event.key === "Enter" && suggestionsOpen && activeChoice >= 0) {
      event.preventDefault();
      addRule(suggestions[activeChoice]);
    }
  }

  async function reload() {
    if (reloading || busy) return;
    reloading = true;
    error = "";
    try { await api.browsePlaylist(playlist.id); }
    catch (cause) { error = cause instanceof Error ? cause.message : String(cause || "Could not reload this playlist."); }
    finally { reloading = false; }
  }

  async function remove() {
    if (busy || !reviewing || !ready || removed !== null || playlistMoved()) return;
    const count = preview.removalCount;
    busy = true;
    error = "";
    try {
      await api.removePlaylistTracks(source.id, cleanupRemovalUris(matching, keptUris), source.snapshot_id);
      removed = count;
      reviewing = false;
    } catch (cause) {
      error = cause instanceof Error ? cause.message : String(cause || "Could not remove these songs. Try again.");
    } finally {
      busy = false;
    }
  }
</script>

{#snippet selectField(heading, ariaLabel, options, value, onchange)}
  <div class="cleanup-field">
    <span class="caps" aria-hidden="true">{heading}</span>
    <Select label={ariaLabel} {options} {value} disabled={frozen} {onchange} />
  </div>
{/snippet}

<dialog
  class="confirm-dialog cleanup-dialog glass-overlay"
  use:modalDialog={{ open: true, busy, onClose: handleDialogClose, focus: () => firstInput?.focus() }}
  aria-labelledby="cleanup-title"
  aria-describedby="cleanup-description"
  aria-busy={busy}
>
  <div class="cleanup-sheet">
    <header class="cleanup-head">
      <span class="tag">Playlist cleanup</span>
      <h2 id="cleanup-title">{removed !== null ? "Cleanup complete" : reviewing ? "Remove these songs?" : "Find songs to remove"}</h2>
      <p id="cleanup-description">
        {#if removed !== null}
          Removed {removed} {removed === 1 ? "playlist entry" : "playlist entries"} from “{source.name}”. The playlist refreshes automatically.
        {:else if reviewing}
          Remove these {preview.removalCount} entries from “{source.name}”? This cannot be undone here. Your liked songs and other playlists stay unchanged.
        {:else}
          Choose rules for “{source?.name ?? playlist.name}”. Nothing is removed until you review and confirm.
        {/if}
      </p>
      {#if removed === null}
        <button type="button" class="btn-round cleanup-close" aria-label="Close" title="Close" disabled={busy} onclick={close}>
          <Icon name="x" size={16} />
        </button>
      {/if}
    </header>

    {#if removed === null}
      <div class="cleanup-body" use:scrollbar>
        {#if stale && !busy}
          <div class="cleanup-notice glass-card alert" role="alert">
            <p>This playlist changed. Your preview is out of date; nothing more can be removed from it.</p>
            <button type="button" class="pill" onclick={useLatest}>Review latest playlist</button>
          </div>
        {:else if !source?.snapshot_id}
          <div class="cleanup-notice glass-card" role="status">
            <p>Waiting for a verified playlist revision. Reload before reviewing removals.</p>
            <button type="button" class="pill" disabled={reloading} onclick={reload}>{reloading ? "Reloading…" : "Reload playlist"}</button>
          </div>
        {/if}

        <fieldset class="cleanup-rules" disabled={frozen}>
          <div class="cleanup-band">
            <h3 class="caps">Rules</h3>
            <span class="cleanup-match">
              <span class="caps" aria-hidden="true">Match</span>
              <Select label="Match rules" options={GROUPINGS} value={grouping} disabled={frozen} onchange={(v) => { grouping = v; previewPage = 0; }} />
            </span>
          </div>
          <p class="cleanup-help">{grouping === "all" ? "A song must meet every rule. Use this to narrow your selection." : "A song can meet any rule. Use this for several artists or albums."}</p>

          {#if rules.length}
            <ul class="chips cleanup-chips" aria-label="Active removal rules">
              {#each rules as rule (rule.id)}
                <li class="chip">
                  <span class="label" title={rule.label}>{rule.label}</span>
                  <button type="button" class="x" title="Remove rule" aria-label={`Remove rule: ${rule.label}`} onclick={() => { rules = rules.filter((item) => item.id !== rule.id); }}>
                    <Icon name="x" size={11} />
                  </button>
                </li>
              {/each}
            </ul>
          {/if}

          <form class="cleanup-builder" onsubmit={(e) => { e.preventDefault(); addRule(); }}>
            {@render selectField("Rule", "Rule type", FIELDS, field, changeField)}
            {#if field === "artist" || field === "album"}
              {@render selectField("Match", `Match ${field}`, IDENTITY_MATCHES, identityOperator, (v) => (identityOperator = v))}
            {:else if field === "song"}
              {@render selectField("Match text", "Match text", TEXT_MATCHES, textOperator, (v) => (textOperator = v))}
            {:else if field === "duration"}
              {@render selectField("Compare", "Compare duration", DURATION_MATCHES, durationOperator, (v) => (durationOperator = v))}
            {/if}
            {#if field === "added-before" || field === "added-after"}
              <div class="cleanup-field">
                <label class="caps" for="cleanup-value">Date</label>
                <span class="field cleanup-date">
                  <input id="cleanup-value" bind:this={firstInput} bind:value={dateValue} type="date" aria-invalid={!!draftError} oninput={() => (draftError = "")} />
                </span>
              </div>
            {:else if field === "older"}
              <div class="cleanup-field">
                <label class="caps" for="cleanup-value">Count</label>
                <span class="field cleanup-amount">
                  <input id="cleanup-value" class="tnum" bind:this={firstInput} bind:value={amount} type="number" min="1" step="1" aria-invalid={!!draftError} oninput={() => (draftError = "")} />
                </span>
              </div>
              {@render selectField("Unit", "Age unit", AGE_UNITS, unit, (v) => (unit = v))}
            {:else if field !== "unavailable"}
              {@const isChoice = field === "artist" || field === "album"}
              <div class="cleanup-field cleanup-input-wrap">
                <label class="caps" for="cleanup-value">{isChoice ? `Find ${field} in this playlist` : field === "song" ? "Song title text" : "Time (m:ss or seconds)"}</label>
                <span class="field">
                  <input
                    id="cleanup-value"
                    bind:this={firstInput}
                    bind:value={query}
                    role={isChoice ? "combobox" : undefined}
                    aria-autocomplete={isChoice ? "list" : undefined}
                    aria-expanded={isChoice ? suggestionsOpen : undefined}
                    aria-controls={isChoice ? "cleanup-suggestions" : undefined}
                    aria-activedescendant={suggestionsOpen && activeChoice >= 0 ? `cleanup-choice-${activeChoice}` : undefined}
                    aria-invalid={!!draftError}
                    autocomplete="off"
                    placeholder={field === "duration" ? "3:30" : field === "song" ? "e.g. live" : `Type an ${field} name…`}
                    oninput={() => { activeChoice = -1; openSuggestions(); draftError = ""; }}
                    onfocus={openSuggestions}
                    onblur={() => { suggestionsOpen = false; }}
                    onkeydown={suggestionKey}
                  />
                </span>
                {#if suggestionsOpen && !frozen && isChoice}
                  <div class="cleanup-suggestions glass-overlay" class:up={suggestionsUp} id="cleanup-suggestions" role="listbox" aria-label={`${field === "artist" ? "Artists" : "Albums"} in this playlist${suggestionMatches.length > suggestions.length ? `, showing the first ${suggestions.length} of ${suggestionMatches.length} matches` : ""}`}>
                    <div class="cleanup-suggestions-scroll" use:scrollbar style:max-height="{suggestionsRoom}px">
                      {#each suggestions as choice, index (choice.key)}
                        {@const hlStart = choice.name.toLowerCase().indexOf(query.trim().toLowerCase())}
                        {@const hlEnd = hlStart + query.trim().length}
                        <button type="button" role="option" id={`cleanup-choice-${index}`} aria-selected={activeChoice === index} tabindex="-1" onpointerdown={(e) => e.preventDefault()} onclick={() => addRule(choice)}>
                          <span>
                            {#if query.trim() && hlStart >= 0}
                              {choice.name.slice(0, hlStart)}<mark>{choice.name.slice(hlStart, hlEnd)}</mark>{choice.name.slice(hlEnd)}
                            {:else}{choice.name}{/if}
                            {#if choice.hint}<small>{field === "artist" ? `Including ${choice.hint}` : choice.hint}</small>{/if}
                          </span>
                          <span class="tnum">{choice.count} {choice.count === 1 ? "entry" : "entries"}</span>
                        </button>
                      {:else}
                        <p>No {field === "artist" ? "artists" : "albums"} in this playlist match.</p>
                      {/each}
                      {#if suggestionMatches.length > suggestions.length}
                        <p>Showing the first {suggestions.length} of {suggestionMatches.length} matches — keep typing to narrow them.</p>
                      {/if}
                    </div>
                  </div>
                {/if}
              </div>
            {/if}
            {#if field !== "artist" && field !== "album"}
              <button type="submit" class="pill">Add rule</button>
            {/if}
          </form>
          {#if draftError}<p class="inline-error" role="alert">{draftError}</p>{/if}
          <p class="cleanup-help">{FIELD_HELP[field]}</p>
        </fieldset>

        <section class="cleanup-preview" aria-labelledby="cleanup-preview-title">
          <div class="cleanup-band">
            <h3 class="caps" id="cleanup-preview-title">{reviewing ? "Entries to remove" : "Removal preview"}</h3>
            <span class="cleanup-meta">
              {#if preview.keptCount}
                <button type="button" class="link-more cleanup-restore" disabled={locked} onclick={() => { if (!locked) keptUris = new Set(); }}>
                  {preview.keptCount} kept · Restore all
                </button>
              {/if}
              <span class="cleanup-count tnum" role="status">{preview.removalCount} of {tracks.length} entries</span>
            </span>
          </div>
          {#if notes.length}
            <ul class="cleanup-notes">
              {#each notes as note (note.text)}
                <li class:warn={note.warn}><span class="dot" aria-hidden="true"></span>{note.text}</li>
              {/each}
            </ul>
          {/if}
          <!-- svelte-ignore a11y_no_noninteractive_tabindex -->
          <div class="cleanup-results" use:scrollbar role="region" tabindex="0" aria-label="Playlist entries that will be removed">
            {#if matching.rows.length}
              <table>
                <colgroup>
                  <col class="cleanup-col-keep" /><col class="cleanup-col-idx" /><col class="cleanup-col-art" />
                  <col /><col class="cleanup-col-album" /><col class="cleanup-col-time" />
                </colgroup>
                <thead>
                  <tr>
                    <th class="caps" scope="col"><span class="sr-only">Remove</span></th>
                    <th class="caps" scope="col">#</th>
                    <th class="caps" scope="col"><span class="sr-only">Artwork</span></th>
                    <th class="caps" scope="col">Song / artist</th>
                    <th class="caps" scope="col">Album</th>
                    <th class="caps" scope="col">Time</th>
                  </tr>
                </thead>
                <tbody>
                  {#each pageRows as row (row.index)}
                    {@const kept = keptUris.has(row.track.uri)}
                    <tr class:cleanup-extra={row.extra && !kept} class:cleanup-kept={kept}>
                      <td class="cleanup-keep">
                        <input class="set-check" type="checkbox" checked={!kept} disabled={locked}
                          aria-label={`Remove ${row.track.name || "this entry"} from this playlist`}
                          onchange={() => toggleKept(row.track.uri)} />
                      </td>
                      <td class="cleanup-idx tnum">{row.index + 1}</td>
                      <td class="cleanup-art">
                        <Cover src={row.track.cover_url} id={row.track.album_id || row.track.uri} name={row.track.album_name || row.track.name} size={36} class="c-art" />
                      </td>
                      <td class="cleanup-song">
                        <strong>{row.track.name || "Untitled song"}</strong>
                        <span>{(row.track.artist_names ?? []).join(", ") || "Unknown artist"}</span>
                        {#if kept}<small class="kept">Kept · not removed</small>
                        {:else if row.extra}<small>Another copy · also removed</small>{/if}
                      </td>
                      <td class="cleanup-album">{row.track.album_name || "Unknown album"}</td>
                      <td class="cleanup-time tnum">{row.track.duration_ms > 0 ? formatTime(row.track.duration_ms) : "—"}</td>
                    </tr>
                  {/each}
                </tbody>
              </table>
            {:else}
              <div class="empty cleanup-empty">
                {#if rules.length}
                  <p class="h">No removable songs match</p>
                  <p class="sub">Adjust your rules, or switch Match to “any rule”.</p>
                {:else}
                  <p class="h">Nothing to preview yet</p>
                  <p class="sub">Add a rule above to see every entry it would remove.</p>
                {/if}
              </div>
            {/if}
          </div>
          {#if pageCount > 1}
            <nav class="cleanup-pagination" aria-label="Removal preview pages">
              <button class="pill sm" disabled={page === 0} onclick={() => (previewPage = page - 1)}>Previous</button>
              <span class="cleanup-count tnum" role="status">{page * PREVIEW_PAGE_SIZE + 1}–{Math.min((page + 1) * PREVIEW_PAGE_SIZE, matching.rows.length)} of {matching.rows.length}</span>
              <button class="pill sm" disabled={page === pageCount - 1} onclick={() => (previewPage = page + 1)}>Next</button>
            </nav>
          {/if}
        </section>
      </div>
    {/if}

    {#if error}
      <div class="cleanup-error" role="alert">
        <p>{error}</p>
        <button type="button" class="pill" disabled={busy || reloading} onclick={reload}>{reloading ? "Reloading…" : "Reload playlist"}</button>
      </div>
    {/if}

    <footer class="dialog-actions cleanup-foot">
      {#if removed !== null}
        <button class="pill accent" onclick={close}>Done</button>
      {:else}
        <button class="pill" disabled={busy} onclick={close}>Cancel</button>
        {#if reviewing}
          <button class="pill" disabled={busy} onclick={() => { reviewing = false; error = ""; }}>Edit rules</button>
          <button class="pill danger" disabled={busy || !ready} onclick={remove}>{busy ? "Removing…" : `${error ? "Retry removing" : "Remove"} ${preview.removalCount} entries`}</button>
        {:else}
          <button class="pill accent" disabled={!ready} onclick={() => { reviewing = true; suggestionsOpen = false; }}>Review {preview.removalCount} removals</button>
        {/if}
      {/if}
    </footer>
  </div>
</dialog>

<style>
  .cleanup-dialog { width: min(860px, calc(100vw - var(--s8))); max-height: calc(100dvh - var(--s8)); overflow: hidden; }
  .cleanup-dialog[open] { display: flex; flex-direction: column; }
  .cleanup-sheet { position: relative; display: flex; flex-direction: column; flex: 1; min-height: 0; padding: 0; }
  .cleanup-head { position: relative; flex: none; padding: var(--s5) var(--s8) var(--s4) var(--s6); border-bottom: 1px solid var(--line); }
  .cleanup-head h2 { margin-top: var(--s2); font-family: var(--font-display); font-size: var(--t-23); font-weight: var(--w-bold); letter-spacing: -0.02em; line-height: 1.15; }
  .cleanup-head > p { margin-top: var(--s2); max-width: 66ch; color: var(--fg-1); font-size: var(--t-13); }
  .cleanup-close { position: absolute; top: var(--s4); right: var(--s5); color: var(--fg-2); }
  .cleanup-body { flex: 1 1 auto; min-height: 0; overflow-y: auto; display: flex; flex-direction: column; gap: var(--s4); padding: var(--s4) var(--s6) var(--s5); }
  .cleanup-notice { position: relative; flex: none; display: flex; align-items: center; justify-content: space-between; gap: var(--s4); padding: var(--s3) var(--s4); border-radius: var(--r2); color: var(--fg-1); font-size: var(--t-12); }
  .cleanup-notice.alert { background: var(--glass-sheen), var(--danger-wash); }
  .cleanup-notice p { min-width: 0; }
  .cleanup-notice button, .cleanup-error button { flex: none; }
  .cleanup-rules { flex: none; border: 0; padding: 0; margin: 0; min-width: 0; }
  .cleanup-band { display: flex; align-items: center; justify-content: space-between; gap: var(--s3); min-height: 24px; }
  .cleanup-band .caps, .cleanup-field .caps { margin: 0; }
  .cleanup-match { display: flex; align-items: center; gap: var(--s2); }
  .cleanup-count { color: var(--count); font-weight: var(--w-med); font-size: var(--t-12); }
  .cleanup-meta { display: flex; align-items: center; gap: var(--s3); }
  .cleanup-restore:disabled { opacity: 0.45; cursor: default; }
  .cleanup-restore:disabled:hover { color: var(--fg-2); }
  .cleanup-help { margin-top: var(--s2); color: var(--fg-2); font-size: var(--t-12); }
  .cleanup-chips { margin: var(--s3) 0 0; padding: 0; list-style: none; }
  .cleanup-chips .chip { background: var(--saved-wash); border-color: color-mix(in srgb, var(--rose-ink) 32%, transparent); color: color-mix(in srgb, var(--rose) 86%, var(--fg)); }
  .cleanup-chips .chip:hover { background: color-mix(in srgb, var(--rose-ink) 22%, transparent); color: var(--rose); }
  .cleanup-chips .chip .x { color: color-mix(in srgb, var(--rose) 60%, transparent); }
  .cleanup-chips .chip .x:hover { color: var(--rose); background: color-mix(in srgb, var(--rose-ink) 26%, transparent); }
  .cleanup-builder { display: flex; flex-wrap: wrap; align-items: flex-end; gap: var(--s3); margin-top: var(--s4); }
  .cleanup-field { display: flex; flex-direction: column; gap: var(--s2); min-width: 0; }
  .cleanup-input-wrap { flex: 1 1 260px; position: relative; }
  .cleanup-builder .field { height: 34px; }
  .cleanup-amount { width: 88px; }
  .cleanup-date { width: 168px; }
  .cleanup-suggestions { position: absolute; z-index: 3; top: calc(100% + var(--s1)); left: 0; right: 0; border-radius: var(--r3); }
  .cleanup-suggestions-scroll { max-height: 200px; overflow-y: auto; overscroll-behavior: contain; padding: var(--s1); }
  .cleanup-suggestions.up { top: auto; bottom: calc(100% + var(--s1)); }
  .cleanup-suggestions button { display: flex; align-items: center; justify-content: space-between; gap: var(--s3); width: 100%; min-height: 32px; padding: var(--s1) var(--s2) var(--s1) var(--s3); border-radius: var(--r2); color: var(--fg-1); font-size: var(--t-13); text-align: left; }
  .cleanup-suggestions button:hover, .cleanup-suggestions button[aria-selected="true"] { background: rgba(255, 255, 255, 0.08); color: var(--fg); }
  .cleanup-suggestions button > span:first-child { min-width: 0; }
  .cleanup-suggestions small { display: block; margin-top: 1px; font-family: var(--font-small); font-size: var(--t-11); color: var(--fg-2); }
  .cleanup-suggestions .tnum { white-space: nowrap; color: var(--count); font-size: var(--t-12); font-weight: var(--w-med); }
  .cleanup-suggestions mark { background: transparent; color: var(--accent); font-weight: var(--w-bold); }
  .cleanup-suggestions p { padding: var(--s3); color: var(--fg-2); font-size: var(--t-12); }
  .cleanup-preview { --preview-floor: 252px; position: relative; display: flex; flex-direction: column; flex: none; padding-top: var(--s4); border-top: 1px solid transparent; border-image: var(--rule-accent) 1; }
  .cleanup-notes { display: flex; flex-direction: column; gap: var(--s2); margin-top: var(--s3); list-style: none; padding: 0; }
  .cleanup-notes li { display: flex; align-items: center; gap: var(--s2); color: var(--fg-1); font-size: var(--t-12); }
  .cleanup-notes .dot { flex: none; width: 5px; height: 5px; border-radius: 50%; background: var(--fg-3); }
  .cleanup-notes .warn .dot { background: var(--love); }
  .cleanup-results { flex: 1 1 auto; min-height: var(--preview-floor); max-height: 320px; overflow: auto; margin-top: var(--s3); box-shadow: inset 0 -1px 0 var(--line); }
  .cleanup-results table { width: 100%; border-collapse: collapse; table-layout: fixed; text-align: left; }
  .cleanup-results th {
    height: 28px; padding: 0 var(--s3); background: var(--tint-strip);
    -webkit-backdrop-filter: var(--frost-strip); backdrop-filter: var(--frost-strip);
    position: sticky; top: 0; z-index: 1; box-shadow: inset 0 -1px 0 var(--line-2); text-align: left;
  }
  .cleanup-results td { padding: var(--s2) var(--s3); vertical-align: middle; border-bottom: 1px solid var(--line); }
  .cleanup-results th:first-child, .cleanup-results td:first-child { padding-left: 0; }
  .cleanup-results th:last-child, .cleanup-results td:last-child { padding-right: 0; }
  .cleanup-col-idx, .cleanup-col-art { width: 48px; }
  .cleanup-results td.cleanup-art { padding-left: 0; }
  .cleanup-col-album { width: 30%; }
  .cleanup-col-time { width: 62px; }
  .cleanup-col-keep { width: 28px; }
  .cleanup-keep .set-check { width: 16px; height: 16px; }
  .cleanup-results th:first-child, .cleanup-results th:last-child { text-align: right; }
  .cleanup-idx { font-family: var(--font-number); font-size: var(--t-12); font-weight: var(--w-med); color: var(--fg-3); text-align: right; }
  .cleanup-song strong, .cleanup-song span, .cleanup-album { overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
  .cleanup-song strong { display: block; color: var(--fg); font-size: var(--t-13); font-weight: var(--w-med); }
  .cleanup-song span { display: block; margin-top: 1px; font-family: var(--font-small); font-size: var(--t-11); color: var(--fg-2); }
  .cleanup-song small { display: block; margin-top: 1px; color: var(--love); font-size: var(--t-11); font-weight: var(--w-med); }
  .cleanup-song small.kept { color: var(--fg-2); }
  .cleanup-album { color: var(--fg-2); font-size: var(--t-12); }
  .cleanup-time { color: var(--fg-2); font-family: var(--font-number); font-size: var(--t-12); text-align: right; }
  tr.cleanup-extra { background: var(--danger-wash); }
  tr.cleanup-kept > td:not(.cleanup-keep) { opacity: 0.5; }
  .cleanup-empty { display: flex; flex-direction: column; justify-content: center; min-height: var(--preview-floor); padding: 0; }
  .cleanup-pagination { display: flex; align-items: center; justify-content: space-between; gap: var(--s3); margin-top: var(--s3); }
  .cleanup-error { flex: none; display: flex; align-items: center; justify-content: space-between; gap: var(--s4); padding: var(--s3) var(--s6); background: var(--danger-wash); color: var(--love); font-size: var(--t-13); }
  .cleanup-foot { flex: none; margin-top: 0; padding: var(--s4) var(--s6); border-top: 1px solid var(--line); flex-wrap: wrap; }
  @media (max-width: 600px) {
    .cleanup-dialog { width: calc(100vw - var(--s4)); max-height: calc(100dvh - var(--s4)); }
    .cleanup-head, .cleanup-error, .cleanup-foot, .cleanup-body { padding-inline: var(--s4); }
    .cleanup-field { flex: 1 1 100%; }
  }
</style>
