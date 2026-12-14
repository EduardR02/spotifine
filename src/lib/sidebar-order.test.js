import { afterEach, expect, test } from "bun:test";
import { installStateStub } from "./test-tauri-mock.js";

installStateStub();
const { session, library, setLibrary, promotePlaylist, libraryRailEntries } = await import("./state.svelte.js");
const {
  pins,
  loadPins,
  togglePin,
  setCustomOrder,
  resetCustomOrder,
  reorderPins,
  reorderRailItem,
} = await import("./pins.svelte.js");

const originalStorage = globalThis.localStorage;
const originalUsername = session.username;
const stored = new Map();

function useAccount(name) {
  session.username = name;
  globalThis.localStorage = {
    getItem: (key) => stored.get(key) ?? null,
    setItem: (key, value) => stored.set(key, value),
  };
  pins.account = null;
  loadPins(name);
}

afterEach(() => {
  stored.clear();
  pins.account = null;
  pins.ids = [];
  pins.folders = [];
  pins.order = [];
  session.username = originalUsername;
  globalThis.localStorage = originalStorage;
});

const playlist = (id, last_activity = null, name = id) => ({ id, name, last_activity, last_played: null });
const leaf = (row) => ({ kind: "playlist", id: row.id });
const folder = (id, children) => ({ kind: "folder", id, name: id, children });
const keys = (entries) => entries.map((e) => (e.kind === "folder" ? `folder:${e.id}` : `playlist:${e.playlist.id}`));

test("custom order persists per account, filters invalid keys, and resets cleanly", () => {
  useAccount("alice");
  setCustomOrder(["playlist:p2", "folder:f1", "playlist:p2", "bad", "playlist:", "folder:"]);
  expect(pins.order).toEqual(["playlist:p2", "folder:f1"]);

  // Reloading same account restores persisted custom order.
  pins.account = null;
  loadPins("alice");
  expect(pins.order).toEqual(["playlist:p2", "folder:f1"]);

  // Switching account isolates custom order.
  useAccount("bob");
  expect(pins.order).toEqual([]);

  useAccount("alice");
  expect(pins.order).toEqual(["playlist:p2", "folder:f1"]);
  resetCustomOrder();
  expect(pins.order).toEqual([]);

  pins.account = null;
  loadPins("alice");
  expect(pins.order).toEqual([]);
});

test("custom order overrides last_activity while newly added items appear at the top", () => {
  const a = playlist("a", 100);
  const b = playlist("b", 500);
  const c = playlist("c", 900);
  const brandNew = playlist("new", 200);
  setLibrary([a, b, c]);
  const tree = [leaf(a), leaf(b), leaf(c)];

  // Default empty order sorts by activity descending.
  expect(keys(libraryRailEntries(library, tree, [], "", [], []))).toEqual(["playlist:c", "playlist:b", "playlist:a"]);

  // Custom order holds exact user positions even after promoting an item.
  const custom = ["playlist:a", "playlist:c", "playlist:b"];
  expect(keys(libraryRailEntries(library, tree, [], "", [], custom))).toEqual(custom);
  promotePlaylist("b", { played: true });
  expect(keys(libraryRailEntries(library, tree, [], "", [], custom))).toEqual(custom);

  // Brand-new playlist not in customOrder sorts ahead of ordered items.
  setLibrary([a, b, c, brandNew]);
  expect(keys(libraryRailEntries(library, [...tree, leaf(brandNew)], [], "", [], custom))).toEqual([
    "playlist:new",
    "playlist:a",
    "playlist:c",
    "playlist:b",
  ]);
});

test("reorderRailItem snapshots current displayed order so unrelated items stay put and collapsed folder items survive", () => {
  useAccount("alice");
  const p1 = playlist("p1", 500);
  const p2 = playlist("p2", 400);
  const p3 = playlist("p3", 300);
  const p4 = playlist("p4", 200);
  setLibrary([p1, p2, p3, p4]);
  const tree = [folder("box", [leaf(p2), leaf(p3)]), leaf(p1), leaf(p4)];

  // First reorder snapshots the current displayed order and moves p4 before p1.
  const initial = libraryRailEntries(library, tree, [], "", [], pins.order);
  expect(keys(initial)).toEqual(["playlist:p1", "folder:box", "playlist:p2", "playlist:p3", "playlist:p4"]);

  expect(reorderRailItem(initial, "playlist:p4", "playlist:p1", "before", null)).toBe(true);
  const afterFirst = libraryRailEntries(library, tree, [], "", [], pins.order);
  expect(keys(afterFirst)).toEqual(["playlist:p4", "playlist:p1", "folder:box", "playlist:p2", "playlist:p3"]);

  // Reorder inside folder: put p3 before p2.
  expect(reorderRailItem(afterFirst, "playlist:p3", "playlist:p2", "before", "box")).toBe(true);
  const afterInside = libraryRailEntries(library, tree, [], "", [], pins.order);
  expect(keys(afterInside)).toEqual(["playlist:p4", "playlist:p1", "folder:box", "playlist:p3", "playlist:p2"]);

  // Collapse folder "box", reorder top-level items, then re-expand: p3 MUST still stay before p2!
  const collapsed = libraryRailEntries(library, tree, [], "", ["box"], pins.order);
  expect(keys(collapsed)).toEqual(["playlist:p4", "playlist:p1", "folder:box"]);
  expect(reorderRailItem(collapsed, "folder:box", "playlist:p4", "before", null)).toBe(true);

  const expanded = libraryRailEntries(library, tree, [], "", [], pins.order);
  expect(keys(expanded)).toEqual(["folder:box", "playlist:p3", "playlist:p2", "playlist:p4", "playlist:p1"]);

  // Reset returns smoothly to recent activity sort.
  resetCustomOrder();
  const reverted = libraryRailEntries(library, tree, [], "", [], pins.order);
  expect(keys(reverted)).toEqual(["playlist:p1", "folder:box", "playlist:p2", "playlist:p3", "playlist:p4"]);
});

test("reorderPins reorders pinned playlists and survives reload", () => {
  const idA = "AAAAAAAAAAAAAAAAAAAAAA";
  const idB = "BBBBBBBBBBBBBBBBBBBBBB";
  const idC = "CCCCCCCCCCCCCCCCCCCCCC";
  stored.set("sr.library-pins:pin-order-user", "[]");
  useAccount("pin-order-user");
  togglePin(idA);
  togglePin(idB);
  togglePin(idC);
  expect(pins.ids).toEqual([idA, idB, idC]);

  setLibrary([playlist(idA, 10), playlist(idB, 500), playlist(idC, 900)]);
  const tree = [leaf({ id: idA }), leaf({ id: idB }), leaf({ id: idC })];
  expect(keys(libraryRailEntries(library, tree, pins.ids, "", [], pins.order))).toEqual([
    `playlist:${idA}`,
    `playlist:${idB}`,
    `playlist:${idC}`,
  ]);

  expect(reorderPins(idC, idA, "before")).toBe(true);
  expect(pins.ids).toEqual([idC, idA, idB]);
  expect(keys(libraryRailEntries(library, tree, pins.ids, "", [], pins.order))).toEqual([
    `playlist:${idC}`,
    `playlist:${idA}`,
    `playlist:${idB}`,
  ]);

  // Survives account reload.
  pins.account = null;
  loadPins("pin-order-user");
  expect(pins.ids).toEqual([idC, idA, idB]);

  // Pinned order always follows pins.ids even if pins.order has a different order or omits a newly pinned playlist.
  const idD = "DDDDDDDDDDDDDDDDDDDDDD";
  setCustomOrder([`playlist:${idA}`, `playlist:${idB}`, `playlist:${idC}`]);
  togglePin(idD);
  setLibrary([playlist(idA, 10), playlist(idB, 500), playlist(idC, 900), playlist(idD, 1000)]);
  const treeWithD = [...tree, leaf({ id: idD })];
  expect(keys(libraryRailEntries(library, treeWithD, pins.ids, "", [], pins.order))).toEqual([
    `playlist:${idC}`,
    `playlist:${idA}`,
    `playlist:${idB}`,
    `playlist:${idD}`,
  ]);

  expect(reorderPins(idA, idD, "after")).toBe(true);
  expect(pins.ids).toEqual([idC, idB, idD, idA]);
  expect(keys(libraryRailEntries(library, treeWithD, pins.ids, "", [], pins.order))).toEqual([
    `playlist:${idC}`,
    `playlist:${idB}`,
    `playlist:${idD}`,
    `playlist:${idA}`,
  ]);
});
