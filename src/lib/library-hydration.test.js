import { beforeAll, expect, test } from "bun:test";
import { installStateStub, installTauriMock } from "./test-tauri-mock.js";

installStateStub();
let applyPlayback, library, libraryState, setLibrary, hydrateLibraryCovers;
beforeAll(async () => {
  ({ applyPlayback, library, libraryState, setLibrary, hydrateLibraryCovers } = await import("./state.svelte.js"));
});

const bridge = () => installTauriMock();
const row = (id, extra = {}) => ({ id, name: id, cover_url: "", cover_urls: [], last_activity: null, ...extra });

test("visible cover hydration fills missing artwork without browsing or changing row identity/order", async () => {
  const { requests, restore } = bridge();
  try {
    applyPlayback({ ready: true, auth_state: "ready", username: "cover-visible", playing: false });
    setLibrary([row("recent", { last_activity: 900 }), row("visible"), row("offscreen"), row("custom", { cover_url: "custom-cover" })]);
    const original = library[1];
    const first = hydrateLibraryCovers(["visible", "custom"]);
    const duplicate = hydrateLibraryCovers(["visible"]);
    await Promise.resolve();
    expect(requests.map(({ command, args }) => ({ command, args }))).toEqual([
      { command: "hydrate_library_covers", args: { ids: ["visible"] } },
    ]);
    requests[0].resolve([{ id: "visible", name: "stale-title", cover_url: "", cover_urls: ["a", "b"], last_activity: 1 }]);
    await Promise.all([first, duplicate]);
    expect(library.map(({ id }) => id)).toEqual(["recent", "visible", "offscreen", "custom"]);
    expect(library[1]).toBe(original);
    expect(original.name).toBe("visible");
    expect(original.cover_urls).toEqual(["a", "b"]);
    expect(library[2].cover_urls).toEqual([]);
    expect(library[3].cover_url).toBe("custom-cover");
  } finally { restore(); }
});

test("a header from the prior account cannot populate the current account's same playlist", async () => {
  const { requests, restore } = bridge();
  try {
    applyPlayback({ ready: true, auth_state: "ready", username: "cover-old", playing: false });
    setLibrary([row("shared")]);
    const old = hydrateLibraryCovers(["shared"]);
    await Promise.resolve();
    applyPlayback({ auth_state: "ready", username: "cover-new", playing: false });
    setLibrary([row("shared", { name: "new-account" })]);
    const current = hydrateLibraryCovers(["shared"]);
    requests[0].resolve([{ id: "shared", cover_url: "old-account-cover" }]);
    await old;
    expect(library[0].cover_url).toBe("");
    expect(requests.length).toBe(2);
    requests[1].resolve([{ id: "shared", cover_url: "new-account-cover" }]);
    await current;
    expect(library[0].cover_url).toBe("new-account-cover");
    expect(library[0].name).toBe("new-account");
  } finally { restore(); }
});

test("a refused header can be retried and a newer cover wins over an in-flight header", async () => {
  const { requests, restore } = bridge();
  try {
    applyPlayback({ ready: true, auth_state: "ready", username: "cover-retry", playing: false });
    setLibrary([row("retry")]);
    const first = hydrateLibraryCovers(["retry"]);
    await Promise.resolve();
    requests[0].reject("header unavailable");
    await expect(first).rejects.toBe("header unavailable");
    const retry = hydrateLibraryCovers(["retry"]);
    await Promise.resolve();
    library[0].cover_url = "newer-custom-cover";
    requests[1].resolve([{ id: "retry", cover_url: "old-header-cover" }]);
    await retry;
    expect(library[0].cover_url).toBe("newer-custom-cover");
  } finally { restore(); }
});

test("setLibrary reconciles unchanged rows, cover_urls, and tree in place when fresh rootlist arrives", () => {
  const tree = [{ kind: "folder", id: "f1", name: "Favs", children: [{ kind: "playlist", id: "p1" }] }];
  const coverUrls = ["https://img/1", "https://img/2"];
  setLibrary(
    [
      row("p1", { name: "First", cover_urls: coverUrls, last_activity: 200 }),
      row("p2", { name: "Second", cover_url: "https://img/p2", last_activity: 100 }),
    ],
    { fresh: false, tree },
  );
  const firstRef = library[0];
  const secondRef = library[1];
  const treeRef = libraryState.tree;
  const urlsRef = firstRef.cover_urls;

  // Fresh network snapshot with identical rows/tree preserves exact references and updates only changed fields.
  setLibrary(
    [
      row("p1", { name: "First", cover_urls: ["https://img/1", "https://img/2"], last_activity: 200 }),
      row("p2", { name: "Second Renamed", cover_url: "", last_activity: 100 }),
    ],
    { fresh: true, tree: [{ kind: "folder", id: "f1", name: "Favs", children: [{ kind: "playlist", id: "p1" }] }] },
  );
  expect(library[0]).toBe(firstRef);
  expect(library[1]).toBe(secondRef);
  expect(library[0].cover_urls).toBe(urlsRef);
  expect(libraryState.tree).toBe(treeRef);
  expect(library[1].name).toBe("Second Renamed");
  expect(library[1].cover_url).toBe("https://img/p2");
});
