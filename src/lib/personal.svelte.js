import { listen } from "@tauri-apps/api/event";
import { openUrl } from "@tauri-apps/plugin-opener";
import { session, sessionEpoch, sessionInvoke, playback, lookupSavedIn, artistFollowChanged, appSettings } from "./state.svelte.js";

/** Personal Spotify developer app state (library writes, user follows, Connect devices). */
export const personal = $state({ status: null, loading: false, error: "" });
let request = null;
let watchedSession = null;
let listening = null;

export function refreshPersonal() {
  const key = `${sessionEpoch()}\u0000${session.username ?? ""}\u0000${playback.auth_state ?? ""}`;
  if (request?.key === key) return request.promise;
  const pending = { key, promise: null };
  const epoch = sessionEpoch();
  personal.loading = true;
  pending.promise = sessionInvoke("personal_api_status").then((status) => {
    if (request === pending && epoch === sessionEpoch()) {
      personal.status = status;
      personal.error = status?.error || "";
    }
    return status;
  }).catch((error) => {
    if (request === pending && epoch === sessionEpoch()) personal.error = String(error);
    throw error;
  }).finally(() => {
    if (request === pending) {
      request = null;
      personal.loading = false;
    }
  });
  request = pending;
  return pending.promise;
}

export function watchPersonal() {
  if (!listening) {
    listening = listen("personal-api-changed", ({ payload }) => {
      request = null;
      personal.loading = false;
      personal.status = payload;
      personal.error = payload?.error || "";
    });
  }
  const key = `${sessionEpoch()}\u0000${session.username ?? ""}\u0000${playback.auth_state ?? ""}`;
  if (watchedSession !== key) {
    watchedSession = key;
    refreshPersonal().catch(() => {});
  }
}

export function personalConnected() {
  return !!personal.status?.connected && !!session.username &&
    personal.status.account_id === session.username;
}

export async function configurePersonal(clientId) {
  const status = await sessionInvoke("personal_api_configure", { clientId: clientId.trim() });
  personal.status = status;
  personal.error = "";
}

export async function authorizePersonal(enableDevices = false) {
  const { url } = await sessionInvoke("personal_api_authorize", { enableDevices });
  await openUrl(url);
  await refreshPersonal();
}

export async function disconnectPersonal() {
  const status = await sessionInvoke("personal_api_disconnect");
  personal.status = status;
  personal.error = "";
}

export function personalDevicesAuthorized() {
  return personalConnected() && !!personal.status?.devices_authorized;
}

export function devicesEnabled() {
  return appSettings.devices_enabled !== false;
}

export function personalDevicesActive() {
  return personalDevicesAuthorized() && devicesEnabled();
}

export async function setLiked(uris, liked) {
  await sessionInvoke("personal_api_set_saved", { uris, saved: liked });
  if (uris.includes(playback.current_uri)) lookupSavedIn(playback.current_uri);
}

export async function setFollowingArtist(artist, following) {
  await sessionInvoke("personal_api_set_saved", { uris: [`spotify:artist:${artist.id}`], saved: following });
  artistFollowChanged(artist, following);
}

export async function followsUser(username) {
  const [value] = await sessionInvoke("personal_api_contains", { uris: [`spotify:user:${username}`] });
  if (typeof value !== "boolean") throw new Error("Spotify returned no follow state");
  return value;
}

export async function setFollowingUser(username, following) {
  await sessionInvoke("personal_api_set_saved", { uris: [`spotify:user:${username}`], saved: following });
}

export const personalApi = {
  devices: () => sessionInvoke("personal_api_devices"),
};
