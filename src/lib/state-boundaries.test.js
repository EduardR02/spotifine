import { afterEach, beforeEach, expect, test } from "bun:test";
import { installStateStub, installTauriMock, settle } from "./test-tauri-mock.js";

installStateStub();
const {
  api, applyPlayback, applySession, playback, session, route, navigate,
  library, libraryState, setLibrary, detail, loadDetail, followed,
  loadTrackCredits, trackCredits, openCredits, credits, closeCredits,
  loadPlaylistRecommendations, removeFromLibrary, addToLibrary,
  renameLibraryFolder, moveLibraryItem, lookupSavedIn, invalidateSavedIn, nowSaved, playCatalogueContext,
} = await import("./state.svelte.js");
const { setFollowingArtist } = await import("./personal.svelte.js");
const { playPlaylistById } = await import("./play.js");

const folder = (name) => ({ kind: "folder", id: "box", name, children: [] });
const track = (id) => ({ id, uri: `spotify:track:${id}`, name: id });
const rejectOf = (p) => p.then(() => null, (error) => error);
let mock, requests, accountNumber = 0;

beforeEach(() => {
  mock = installTauriMock();
  requests = mock.requests;
  applyPlayback({ ready: true, auth_state: "ready", username: `boundary-${++accountNumber}`, playing: false });
});
afterEach(() => {
  applySession({ auth_state: "logged_out", username: null });
  applyPlayback({ playing: false });
  closeCredits();
  mock.restore();
});

test("panel and dialog share pending credits, including a reopened dialog", async () => {
  loadTrackCredits(track("credits-shared"));
  openCredits(track("credits-shared"));
  closeCredits();
  openCredits(track("credits-shared"));
  expect(requests.filter((r) => r.command === "browse_track_credits")).toHaveLength(1);
  requests[0].resolve({ groups: [{ title: "Performed by", contributors: [{ name: "Singer" }] }] });
  await settle();
  expect(trackCredits.loading).toBe(false);
  expect(credits.loading).toBe(false);
  expect(credits.data.groups[0].contributors[0].name).toBe("Singer");
  expect(trackCredits.data).toBe(credits.data);
});

test("superseded credits still warm the shared cache and rejected reads may retry", async () => {
  loadTrackCredits(track("credits-away"));
  loadTrackCredits(track("credits-current"));
  requests[0].resolve({ groups: [], id: "credits-away" });
  requests[1].resolve({ groups: [], id: "credits-current" });
  await settle();
  openCredits(track("credits-away"));
  expect(credits.data.id).toBe("credits-away");
  expect(trackCredits.data.id).toBe("credits-current");
  expect(requests).toHaveLength(2);
  openCredits(track("credits-retry"));
  requests[2].reject(new Error("offline"));
  await settle();
  expect(credits.loading).toBe(false);
  expect(credits.data).toBeNull();
  expect(credits.error).toBeTruthy();
  openCredits(track("credits-retry"));
  requests[3].resolve({ groups: [{ title: "Performed by", contributors: [{ name: "Retry singer" }] }], id: "credits-retry" });
  await settle();
  expect(credits.data.id).toBe("credits-retry");
  expect(credits.data.groups[0].contributors[0].name).toBe("Retry singer");
  expect(credits.error).toBeNull();
});

test("logout clears private library/detail and late detail cannot publish into another account", async () => {
  setLibrary([{ id: "private", name: "Private collection" }], { fresh: true, tree: [folder("Private folder")] });
  navigate("playlist", "private");
  loadDetail();
  const old = requests[0];
  applySession({ auth_state: "logged_out", username: null });
  expect([library.length, libraryState.loaded, libraryState.tree, detail.playlist, route.name]).toEqual([0, false, [], null, "library"]);
  applyPlayback({ ready: true, auth_state: "ready", username: "boundary-new", playing: false });
  old.resolve({ id: "private", name: "Private collection", tracks: [track("private-track")] });
  await settle();
  expect(detail.playlist).toBeNull();
  expect(library).toHaveLength(0);
});

test("playlist cards start an automatic playlist run, without crediting a replaced account", async () => {
  const playing = playPlaylistById("card");
  const tracks = [track("first"), track("second"), track("first")];
  requests[0].resolve({ id: "card", tracks });
  await settle();
  expect(requests[1]).toMatchObject({
    command: "play_playlist_row",
    args: { selection: { rows: tracks }, index: 0, context: "playlist:card", automaticStart: true },
  });
  applySession({ auth_state: "ready", username: "other-card-account" });
  requests[1].resolve({ receipt: { install: "card", revision: 1 }, queue_revision: 1 });
  await playing;
  expect(requests.map((request) => request.command)).toEqual(["browse_playlist", "play_playlist_row"]);
});

test("same-account temporary disconnect preserves offline content but fences in-flight pages", async () => {
  const account = session.username;
  const offline = { id: "offline", tracks: [track("kept")] };
  setLibrary([{ id: "offline", name: "Offline" }], { fresh: true });
  navigate("playlist", "offline");
  detail.playlist = offline;
  const rejected = rejectOf(api.browseLikedSongs());
  applyPlayback({ auth_state: "disconnected", username: null, playing: false });
  expect([library[0].id, detail.playlist, route.id]).toEqual(["offline", offline, "offline"]);
  requests[0].resolve({ tracks: [track("old-page")], next_cursor: null });
  expect(await rejected).toBeInstanceOf(Error);
  applyPlayback({ ready: true, auth_state: "ready", username: account, playing: false });
  await settle();
  expect([detail.playlist, library[0].id, requests.length]).toEqual([offline, "offline", 1]);
});

test("account switch discards pending and cached recommendations and credits", async () => {
  const old = rejectOf(loadPlaylistRecommendations("shared", "snapshot"));
  applyPlayback({ ready: true, auth_state: "ready", username: "rec-new", playing: false });
  const current = loadPlaylistRecommendations("shared", "snapshot");
  expect(requests).toHaveLength(2);
  requests[1].resolve({ tracks: [track("new-account")] });
  const tracks = await current;
  requests[0].resolve({ tracks: [track("old-account")] });
  expect(await old).toBeInstanceOf(Error);
  expect(await loadPlaylistRecommendations("shared", "snapshot")).toBe(tracks);
  expect(tracks[0].id).toBe("new-account");

  loadTrackCredits(track("credits-account"));
  requests[2].resolve({ groups: [], id: "account-a" });
  await settle();
  applyPlayback({ ready: true, auth_state: "ready", username: "resolved-new", playing: false });
  const second = loadPlaylistRecommendations("shared", "snapshot");
  openCredits(track("credits-account"));
  expect(requests).toHaveLength(5);
  requests[3].resolve({ tracks: [track("account-b")] });
  requests[4].resolve({ groups: [], id: "account-b" });
  expect((await second)[0].id).toBe("account-b");
  await settle();
  expect(credits.data.id).toBe("account-b");
});

test("failed old-account collection mutations cannot restore or insert rows into the new library", async () => {
  setLibrary([{ id: "old", name: "Old" }]);
  const removal = removeFromLibrary("old");
  const addition = addToLibrary({ id: "old-added", name: "Old added", tracks: [track("not-summary")] });
  applyPlayback({ ready: true, auth_state: "ready", username: "mutation-new", playing: false });
  setLibrary([{ id: "new", name: "New" }]);
  requests[0].reject(new Error("old removal failed"));
  requests[1].resolve({ id: "old-added", name: "Old added" });
  expect([await removal, await addition]).toEqual([false, false]);
  expect(library.map((row) => row.id)).toEqual(["new"]);
});

test("queued optimistic folder edits use only settled rollback baselines and fence account switches", async () => {
  setLibrary([], { tree: [folder("Original")] });
  const first = renameLibraryFolder("box", "First");
  const second = renameLibraryFolder("box", "Second");
  expect(libraryState.tree[0].name).toBe("First");
  expect(requests).toHaveLength(1);
  requests[0].reject(new Error("first failed"));
  expect(await first).toBe(false);
  await settle();
  expect(libraryState.tree[0].name).toBe("Second");
  requests[1].reject(new Error("second failed"));
  expect(await second).toBe(false);
  expect(libraryState.tree[0].name).toBe("Original");
  expect(await moveLibraryItem({ kind: "folder", id: "box" }, "box")).toBe(false);

  const a = renameLibraryFolder("box", "First");
  const b = renameLibraryFolder("box", "Second");
  applyPlayback({ ready: true, auth_state: "ready", username: "folder-new", playing: false });
  setLibrary([], { tree: [folder("New account")] });
  requests[2].resolve(null);
  expect([await a, await b, requests.length, libraryState.tree[0].name]).toEqual([false, false, 3, "New account"]);
});

test("hiding membership state fences a pending lookup without issuing another read", async () => {
  const lookup = lookupSavedIn("spotify:track:saved");
  invalidateSavedIn();
  requests[0].resolve([{ id: "liked", name: "Liked Songs" }]);
  await lookup;
  expect(nowSaved.refs).toEqual([]);
  expect(requests).toHaveLength(1);
});

test("an old-account artist follow completion cannot patch the new account", async () => {
  followed.loaded = true;
  const rejected = rejectOf(setFollowingArtist({ id: "old-artist", name: "Old artist" }, true));
  applyPlayback({ ready: true, auth_state: "ready", username: "follow-new", playing: false });
  followed.loaded = true;
  followed.artists = [{ id: "new-artist", name: "New artist" }];
  requests[0].resolve(null);
  expect(await rejected).toBeInstanceOf(Error);
  expect(followed.artists.map((a) => a.id)).toEqual(["new-artist"]);
});

test("catalogue backfill handles early state events and fences superseded setups", async () => {
  playback.shuffle = false;
  const first = track("first-tail");
  const pending = playCatalogueContext([{ id: "first-release", tracks: [first] }], "deferred-artist", ["albums"], 4, 0);
  applyPlayback({ queue: [first], queue_revision: 0, current_index: 0, current_uri: first.uri, playing: false });
  await settle();
  expect(requests.map((r) => r.command)).toEqual(["play_queue"]);
  requests[0].resolve(null);
  await pending;
  await settle();
  expect(requests[1]).toMatchObject({ command: "browse_artist_catalogue", args: { offset: 4 } });
  requests[1].resolve({ releases: [{ id: "next-release", tracks: [track("next-page")] }], next_offset: null });
  await settle();
  expect(requests[2].command).toBe("add_queue_batch");
  expect(requests[2].args.tracks[0].id).toBe("next-page");
  requests[2].resolve(null);
  await settle();
  expect(playback.current_index).toBe(0);

  const s = track("superseded-tail");
  const old = playCatalogueContext([{ id: "superseded-release", tracks: [s] }], "superseded-artist", ["albums"], 4, 0);
  applyPlayback({ queue: [s], queue_revision: 0, current_index: 0, current_uri: s.uri, playing: false });
  const replacement = api.playQueue([track("replacement")], 0, "replacement");
  requests[4].resolve(null);
  await replacement;
  requests[3].resolve(null);
  await old;
  await settle();
  expect(requests.slice(3).map((r) => r.command)).toEqual(["play_queue", "play_queue"]);
});

test("clearing the panel track fences its pending credits without losing the reusable answer", async () => {
  loadTrackCredits(track("cleared-credits"));
  loadTrackCredits(null);
  requests[0].resolve({ groups: [], id: "cleared-credits" });
  await settle();
  expect([trackCredits.id, trackCredits.data]).toEqual([null, null]);
  openCredits(track("cleared-credits"));
  expect(credits.data.id).toBe("cleared-credits");
  expect(requests).toHaveLength(1);
});

test("a missing identity during disconnect does not hide a later real account switch", () => {
  setLibrary([{ id: "account-a-private", name: "A private" }], { fresh: true });
  applyPlayback({ auth_state: "disconnected", username: null, playing: false });
  expect(library[0].id).toBe("account-a-private");
  applyPlayback({ ready: true, auth_state: "ready", username: "reconnect-account-b", playing: false });
  expect([library.length, libraryState.loaded, route.name]).toEqual([0, false, "library"]);
});
