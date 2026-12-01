import { afterAll, beforeAll, expect, test } from "bun:test";
import { installStateStub, installTauriMock } from "./test-tauri-mock.js";

installStateStub();
const commands = [];
let mock, state;

beforeAll(async () => {
  mock = installTauriMock((command) => {
    commands.push(command);
    if (command === "get_presentation") return Promise.resolve("Alex Rivera");
    if (command === "get_state") {
      return Promise.resolve({
        playback: { ready: true, auth_state: "ready", username: "real-account", playing: false },
        playlists: [], playlist_tree: [], library_fresh: false, settings: {},
      });
    }
    return Promise.resolve(null);
  });
  state = await import("./state.svelte.js?presentation");
  await state.initEvents();
  await new Promise((resolve) => setTimeout(resolve, 0));
});

afterAll(() => mock.restore());

test("the presented name is known before any identity, and stands in for the account's", () => {
  expect(commands[0]).toBe("get_presentation");
  expect(state.presentation.name).toBe("Alex Rivera");
  expect(state.session.username).toBe("Alex Rivera");
  expect(state.playback.username).toBe("Alex Rivera");

  mock.emit("session", { auth_state: "ready", username: "real-account", error: null });
  expect(state.session.username).toBe("Alex Rivera");
  mock.emit("state", { ready: true, auth_state: "ready", username: "real-account" });
  expect(state.playback.username).toBe("Alex Rivera");

  // Signed out is still signed out.
  state.applySession({ auth_state: "needs_login", username: "" });
  expect(state.session.username).toBeNull();
  state.applySession({ auth_state: "ready", username: "real-account" });
  expect(state.session.username).toBe("Alex Rivera");
});

test("the library is the configured one: no stored snapshot, configured order, no listening", () => {
  expect(state.libraryState.loaded).toBe(false);
  mock.emit("library_cached", { playlists: [{ id: "stored" }], playlist_tree: [] });
  expect(state.library.length).toBe(0);
  expect(state.libraryState.loaded).toBe(false);

  const rows = [
    { id: "p1", uri: "spotify:playlist:p1", name: "First" },
    { id: "al1", uri: "spotify:album:al1", name: "An Album" },
    { id: "p2", uri: "spotify:playlist:p2", name: "Last" },
  ];
  mock.emit("library", { playlists: rows, playlist_tree: rows.map(({ id }) => ({ kind: "playlist", id })) });
  expect(state.library.map((row) => row.id)).toEqual(["p1", "al1", "p2"]);
  expect(state.libraryState.fresh).toBe(true);
  expect(state.libraryKind(state.library[1])).toBe("album");
  expect(state.libraryKind(state.library[0])).toBe("playlist");

  // Playing the last one neither moves it nor makes it recently played.
  expect(state.promotePlaylist("p2", { played: true })).toBe(false);
  expect(state.library.map((row) => row.id)).toEqual(["p1", "al1", "p2"]);
  expect(state.library[2].last_played).toBeUndefined();
});

test("the account's own collection and profile are not routes, and download marks are hidden", async () => {
  state.navigate("library");
  state.navigate("liked");
  expect(state.route.name).toBe("library");
  state.navigate("profile", "Alex Rivera");
  expect(state.route.name).toBe("library");
  state.navigate("profile");
  expect(state.route.name).toBe("library");
  state.navigate("profile", "spotify");
  expect(state.route).toMatchObject({ name: "profile", id: "spotify" });
  state.navigate("album", "al1");
  expect(state.route).toMatchObject({ name: "album", id: "al1" });

  expect(state.isCached({ id: "t", cached: true })).toBe(false);

  const before = commands.length;
  await state.ensurePersonalizedDiscovery(state.library);
  expect(commands.slice(before)).not.toContain("search");
});
