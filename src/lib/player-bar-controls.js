export const CONTROLS_KEY = "sr.player-bar-controls";

export const CONTROL_OPTIONS = [
  { key: "speed", label: "Speed controls", icon: "clock" },
  { key: "lyrics", label: "Lyrics button", icon: "lyrics" },
  { key: "mute", label: "Mute button", icon: "volume" },
  { key: "artwork", label: "Cover artwork", icon: "album" },
  { key: "metadata", label: "Title and artist", icon: "artist" },
  { key: "library", label: "Library checkmark / heart", icon: "heart" },
];

function normalizeProfile(saved) {
  return {
    speed: saved?.speed !== false,
    lyrics: saved?.lyrics !== false,
    mute: saved?.mute !== false,
    artwork: saved?.artwork !== false,
    metadata: saved?.metadata !== false,
    library: saved?.library !== false,
  };
}

/**
 * Reads separate player-bar visibility presets for when the right-hand Now
 * Playing panel is closed vs open. A flat object from earlier builds seeds
 * both presets so existing choices are preserved until customized apart.
 */
export function readControlProfiles(storage = typeof localStorage !== "undefined" ? localStorage : null) {
  let saved = null;
  try {
    saved = storage ? JSON.parse(storage.getItem(CONTROLS_KEY)) : null;
  } catch {
    // Unavailable or invalid storage leaves every control visible.
  }
  const hasSplit = Boolean(saved && typeof saved === "object" && ("open" in saved || "closed" in saved));
  return {
    closed: normalizeProfile(hasSplit ? saved.closed : saved),
    open: normalizeProfile(hasSplit ? saved.open : saved),
  };
}

export function writeControlProfiles(profiles, storage = typeof localStorage !== "undefined" ? localStorage : null) {
  if (!storage) return;
  try {
    storage.setItem(CONTROLS_KEY, JSON.stringify({
      closed: normalizeProfile(profiles.closed),
      open: normalizeProfile(profiles.open),
    }));
  } catch {
    // Like panel width, preferences stay session-local without storage.
  }
}
