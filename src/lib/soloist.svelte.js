import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { api, appSettings, playback } from "./state.svelte.js";

/** Reactive Spotify Soloist status mirrored from the native SoloistManager. */
export const soloist = $state({ status: null, loading: false, error: "" });

let listening = null;
let initialized = false;
let pending = null;

function applyStatus(status) {
  if (!status || typeof status !== "object") return;
  soloist.status = status;
  soloist.error = status.error || "";
}

export function refreshSoloist() {
  if (pending) return pending;
  soloist.loading = true;
  const req = invoke("soloist_status")
    .then((status) => {
      if (pending === req) applyStatus(status);
      return status;
    })
    .catch((error) => {
      if (pending === req) soloist.error = String(error);
      throw error;
    })
    .finally(() => {
      if (pending === req) {
        pending = null;
        soloist.loading = false;
      }
    });
  pending = req;
  return req;
}

export function watchSoloist() {
  if (!listening) {
    listening = listen("soloist-status", ({ payload }) => {
      pending = null;
      soloist.loading = false;
      applyStatus(payload);
    });
  }
  if (!initialized) {
    initialized = true;
    refreshSoloist().catch(() => {});
  }
}

export function soloistBackendSelected() {
  return appSettings.playback_backend === "soloist";
}

/** True only when playing locally through the built-in librespot DSP pipeline. */
export function localDspAvailable() {
  return !playback.output_device_id && appSettings.playback_backend !== "soloist";
}

export async function setPlaybackBackend(backend) {
  const result = await api.setPlaybackBackend(backend);
  if (result?.soloist) applyStatus(result.soloist);
  return result;
}

export async function saveSoloistApiKey(key) {
  const status = await invoke("soloist_set_api_key", { key: key.trim() });
  applyStatus(status);
  return status;
}

export async function clearSoloistApiKey() {
  const status = await invoke("soloist_clear_api_key");
  applyStatus(status);
  return status;
}

export async function installOrUpdateSoloist() {
  const outcome = await invoke("soloist_install_or_update");
  if (outcome?.status) applyStatus(outcome.status);
  else if (outcome) applyStatus(outcome);
  return outcome;
}

export async function resetSoloistSession() {
  const status = await invoke("soloist_reset_session");
  applyStatus(status);
  return status;
}
