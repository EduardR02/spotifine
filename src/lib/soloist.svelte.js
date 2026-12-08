import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { api } from "./state.svelte.js";

/** Reactive Spotify Soloist status mirrored from the native SoloistManager. */
export const soloist = $state({ status: null, loading: false, error: "" });

let pending = null;
let statusSeq = 0;
let bannerAutoSwitchPending = $state(false);

export function requestBannerSoloistSwitch() {
  bannerAutoSwitchPending = true;
}

export function consumeBannerSoloistSwitch() {
  if (!bannerAutoSwitchPending) return false;
  bannerAutoSwitchPending = false;
  return true;
}

function applyStatus(status, minSeq = 0) {
  if (!status || typeof status !== "object") return;
  if (minSeq && statusSeq !== minSeq) return;
  soloist.status = status;
  soloist.error = status.error || "";
}

export function refreshSoloist() {
  if (pending) return pending;
  soloist.loading = true;
  const seq = statusSeq;
  const req = invoke("soloist_status")
    .then((status) => {
      if (pending === req) applyStatus(status, seq);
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
  let alive = true;
  let unlisten = null;
  const pull = () => { if (alive) refreshSoloist().catch(() => {}); };
  listen("soloist-status", ({ payload }) => {
    if (!alive) return;
    statusSeq += 1;
    pending = null;
    soloist.loading = false;
    applyStatus(payload);
  }).then((fn) => {
    if (!alive) return fn();
    unlisten = fn;
    pull();
  }, pull).catch(() => {});
  return () => {
    alive = false;
    pending = null;
    soloist.loading = false;
    unlisten?.().catch(() => {});
  };
}

export async function setPlaybackBackend(backend) {
  pending = null;
  const seq = statusSeq;
  const result = await api.setPlaybackBackend(backend);
  if (result?.soloist) applyStatus(result.soloist, seq);
  return result;
}

export async function saveSoloistApiKey(key) {
  pending = null;
  const seq = statusSeq;
  const status = await invoke("soloist_set_api_key", { key: key.trim() });
  applyStatus(status, seq);
  return status;
}

export async function clearSoloistApiKey() {
  pending = null;
  const seq = statusSeq;
  const status = await invoke("soloist_clear_api_key");
  applyStatus(status, seq);
  return status;
}

export async function installOrUpdateSoloist() {
  pending = null;
  const seq = statusSeq;
  const outcome = await invoke("soloist_install_or_update");
  if (outcome?.status) applyStatus(outcome.status, seq);
  else if (outcome) applyStatus(outcome, seq);
  return outcome;
}

export async function resetSoloistSession() {
  pending = null;
  const seq = statusSeq;
  const status = await invoke("soloist_reset_session");
  applyStatus(status, seq);
  return status;
}
