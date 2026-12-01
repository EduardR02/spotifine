import { expect, test } from "bun:test";
import { installStateStub, installTauriMock } from "./test-tauri-mock.js";

installStateStub();
const { applyPlayback, initEvents, playback, session, library, libraryState } = await import("./state.svelte.js");

test("ready playback hydrates identity and a late startup snapshot cannot replace a newer session", async () => {
  const previousPlayback = { ...playback };
  const previousSession = { ...session };
  const previousLibrary = [...library];
  const previousLibraryState = { ...libraryState };
  let resolveSnapshot;
  const snapshot = new Promise((resolve) => { resolveSnapshot = resolve; });
  const mock = installTauriMock((command) => {
    if (command === "get_state") return snapshot;
    return Promise.reject(new Error(`Unexpected command: ${command}`));
  });
  try {
    applyPlayback({ auth_state: "logged_out", username: null, playing: false });
    applyPlayback({ ready: true, auth_state: "ready", username: "alice", playing: false });
    expect(session.username).toBe("alice");
    expect(playback.username).toBe("alice");
    applyPlayback({ position_ms: 100 });
    expect(session.username).toBe("alice");

    applyPlayback({ auth_state: "logged_out", username: null, playing: false });
    expect(session.username).toBeNull();
    await initEvents();
    mock.emit("session", { auth_state: "ready", username: "bob", error: null });
    resolveSnapshot({
      playback: { ready: true, auth_state: "ready", username: "alice", playing: false },
      playlists: [],
      library_fresh: false,
    });
    await new Promise((resolve) => setTimeout(resolve, 0));
    expect([session.username, playback.username, playback.auth_state]).toEqual(["bob", "bob", "ready"]);
  } finally {
    applyPlayback({ playing: false });
    Object.assign(playback, previousPlayback);
    Object.assign(session, previousSession);
    library.splice(0, library.length, ...previousLibrary);
    Object.assign(libraryState, previousLibraryState);
    mock.restore();
  }
});
