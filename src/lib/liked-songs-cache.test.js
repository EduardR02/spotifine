import { afterAll, beforeAll, expect, test } from "bun:test";
import { installStateStub, installTauriMock } from "./test-tauri-mock.js";

installStateStub();
const { api, applyPlayback, savedTracksChanged } = await import("./state.svelte.js");
let mock, walks;
beforeAll(() => {
  mock = installTauriMock();
  walks = mock.requests;
});
afterAll(() => mock.restore());

function page(ids) {
  return {
    tracks: ids.map((id) => ({ id, uri: `spotify:track:${id}`, name: `Track ${id}`, duration_ms: 180_000, cached: false })),
    next_cursor: null,
  };
}

const idsOf = (detail) => detail.tracks.map((row) => row.id);

test("an account change during a walk is not answered by that walk", async () => {
  applyPlayback({ auth_state: "ready", username: "alice" });
  const alice = api.browseLikedSongs(null);
  const stale = alice.then(() => ({ rejected: false }), (error) => ({ rejected: true, error }));
  expect(walks.length).toBe(1);

  applyPlayback({ auth_state: "ready", username: "bob" });
  const bob = api.browseLikedSongs(null);
  expect(walks.length).toBe(2);

  walks[0].resolve(page(["alice"]));
  walks[1].resolve(page(["bob"]));
  expect(idsOf(await bob)).toEqual(["bob"]);
  const outcome = await stale;
  expect(outcome.rejected).toBe(true);
  expect(outcome.error).toBeInstanceOf(Error);
  expect(idsOf(await api.browseLikedSongs(null))).toEqual(["bob"]);
  expect(walks.length).toBe(2);
});

test("a cached page does not outlive the account it was walked for", async () => {
  applyPlayback({ auth_state: "ready", username: "carol" });
  const walked = walks.length;
  const carol = api.browseLikedSongs(null);
  walks.at(-1).resolve(page(["carol"]));
  expect(idsOf(await carol)).toEqual(["carol"]);
  expect(idsOf(await api.browseLikedSongs(null))).toEqual(["carol"]);
  expect(walks.length).toBe(walked + 1);

  applyPlayback({ auth_state: "ready", username: "dave" });
  const dave = api.browseLikedSongs(null);
  expect(walks.length).toBe(walked + 2);
  walks.at(-1).resolve(page(["dave"]));
  expect(idsOf(await dave)).toEqual(["dave"]);
});

test("a change to Liked Songs in the membership index drops the cached page", async () => {
  applyPlayback({ auth_state: "ready", username: "erin" });
  const first = api.browseLikedSongs(null);
  walks.at(-1).resolve(page(["one"]));
  await first;
  const before = walks.length;
  expect(idsOf(await api.browseLikedSongs(null))).toEqual(["one"]);
  expect(walks.length).toBe(before);

  savedTracksChanged();
  const refreshed = api.browseLikedSongs(null);
  expect(walks.length).toBe(before + 1);
  walks.at(-1).resolve(page(["two", "one"]));
  expect(idsOf(await refreshed)).toEqual(["two", "one"]);
});
