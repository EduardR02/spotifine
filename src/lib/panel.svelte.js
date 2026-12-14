import { ui, setNowPlayingOpen } from "./state.svelte.js";

/* Now-playing panel width (persisted dragged width, fits flag, active drag flag, lyrics mode). */
const WIDTH_KEY = "sr.now-playing-width";

function readWidth() {
  try {
    const value = Number(localStorage.getItem(WIDTH_KEY));
    return value > 0 ? value : null;
  } catch {
    return null;
  }
}

export const panel = $state({ width: readWidth(), fits: true, resizing: false, lyrics: false });

/** The one write point for the dragged width; null goes back to automatic. */
export function setPanelWidth(width) {
  panel.width = width > 0 ? width : null;
  try {
    if (panel.width) localStorage.setItem(WIDTH_KEY, String(panel.width));
    else localStorage.removeItem(WIDTH_KEY);
  } catch {
    /* private mode / storage disabled: the width stays session-local */
  }
}

export function setPanelLyrics(enabled) {
  panel.lyrics = !!enabled;
}

/**
 * Toggle Lyrics in the right-hand Now Playing panel:
 * - Panel closed & fits -> opens panel directly into Lyrics (through optional morph callback)
 * - Panel open on Artwork/Canvas -> switches to Lyrics
 * - Panel open on Lyrics -> switches back to Artwork/Canvas
 */
export function togglePanelLyrics(morph = (fn) => fn()) {
  if (!panel.fits) return;
  if (!ui.nowPlayingOpen) {
    morph(() => {
      panel.lyrics = true;
      setNowPlayingOpen(true);
    });
  } else {
    panel.lyrics = !panel.lyrics;
  }
}

/** Closes/opens the Now Playing panel; closing resets lyrics mode so reopening returns to Artwork/Canvas. */
export function toggleNowPlayingPanel(morph = (fn) => fn()) {
  const next = !ui.nowPlayingOpen;
  morph(() => {
    if (!next) panel.lyrics = false;
    setNowPlayingOpen(next);
  });
}

/** The panel is on screen: asked for, and there is room for it. */
export function nowPlayingShown() {
  return ui.nowPlayingOpen && panel.fits;
}
