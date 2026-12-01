import { ui } from "./state.svelte.js";

/* Now-playing panel width (persisted dragged width, fits flag, active drag flag). */
const WIDTH_KEY = "sr.now-playing-width";

function readWidth() {
  try {
    const value = Number(localStorage.getItem(WIDTH_KEY));
    return value > 0 ? value : null;
  } catch {
    return null;
  }
}

export const panel = $state({ width: readWidth(), fits: true, resizing: false });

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

/** The panel is on screen: asked for, and there is room for it. */
export function nowPlayingShown() {
  return ui.nowPlayingOpen && panel.fits;
}
