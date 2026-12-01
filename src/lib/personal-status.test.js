import { beforeAll, expect, test } from "bun:test";
import { installStateStub, installTauriMock } from "./test-tauri-mock.js";

installStateStub();
let applyPlayback, personal, personalConnected, refreshPersonal, watchPersonal;
beforeAll(async () => {
  ({ applyPlayback } = await import("./state.svelte.js"));
  ({ personal, personalConnected, refreshPersonal, watchPersonal } = await import("./personal.svelte.js"));
});

test("personal connection refreshes after startup playback login and cannot regress from its earlier status", async () => {
  const mock = installTauriMock();
  try {
    applyPlayback({ auth_state: "needs_login", username: null, playing: false });
    watchPersonal();
    const starting = refreshPersonal();
    expect(mock.requests.length).toBe(1);
    applyPlayback({ ready: true, auth_state: "ready", username: "status-ready", playing: false });
    watchPersonal();
    watchPersonal();
    const ready = refreshPersonal();
    expect(mock.requests.map((r) => r.command)).toEqual(["personal_api_status", "personal_api_status"]);
    mock.requests[1].resolve({ connected: true, account_id: "status-ready" });
    await ready;
    expect(personalConnected()).toBe(true);
    mock.requests[0].resolve({ connected: false, account_id: null });
    await starting;
    expect(personalConnected()).toBe(true);
    expect(personal.loading).toBe(false);
  } finally {
    mock.restore();
  }
});
