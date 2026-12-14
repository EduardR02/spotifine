import { expect, test } from "bun:test";
import {
  isFolderOrDescendant,
  isRailReorderNoop,
  resolveRailTarget,
} from "./sidebar-dnd.js";

const rect = (top, height = 44) => ({ top, bottom: top + height, height });

const draggedPlaylist = (id = "src", extra = {}) => ({
  kind: "playlist",
  id,
  key: `playlist:${id}`,
  parent: null,
  pinned: false,
  canMerge: true,
  ...extra,
});

const draggedFolder = (id = "f-src", extra = {}) => ({
  kind: "folder",
  id,
  key: `folder:${id}`,
  parent: null,
  pinned: false,
  canMerge: false,
  ...extra,
});

const hitPlaylist = (id = "dst", extra = {}) => ({
  kind: "playlist",
  id,
  name: `Playlist ${id}`,
  key: `playlist:${id}`,
  parent: null,
  depth: 0,
  pinned: false,
  writable: true,
  rect: rect(100, 100),
  ...extra,
});

const hitFolder = (id = "f-dst", extra = {}) => ({
  kind: "folder",
  id,
  name: `Folder ${id}`,
  key: `folder:${id}`,
  parent: null,
  depth: 0,
  collapsed: true,
  count: 2,
  firstChildKey: null,
  rect: rect(200, 100),
  ...extra,
});

test("writable target playlist splits into top 28% before, center 44% merge, bottom 28% after", () => {
  const src = draggedPlaylist();
  const dst = hitPlaylist();

  // Top 28%: y=127 (ratio 0.27) -> reorder before
  expect(resolveRailTarget(src, 127, dst)).toMatchObject({
    kind: "reorder",
    key: "playlist:dst",
    position: "before",
    parent: null,
    depth: 0,
    pinned: false,
  });

  // Center 44%: y=128..172 (ratio 0.28..0.72) -> merge
  expect(resolveRailTarget(src, 128, dst)).toEqual({
    kind: "merge",
    playlistId: "dst",
    playlistName: "Playlist dst",
  });
  expect(resolveRailTarget(src, 150, dst)).toEqual({
    kind: "merge",
    playlistId: "dst",
    playlistName: "Playlist dst",
  });
  expect(resolveRailTarget(src, 172, dst)).toEqual({
    kind: "merge",
    playlistId: "dst",
    playlistName: "Playlist dst",
  });

  // Bottom 28%: y=173 (ratio 0.73) -> reorder after
  expect(resolveRailTarget(src, 173, dst)).toMatchObject({
    kind: "reorder",
    key: "playlist:dst",
    position: "after",
  });
});

test("2px hysteresis prevents flicker right across the 28%/72% merge/reorder border", () => {
  const src = draggedPlaylist();
  const dst = hitPlaylist("dst", { rect: rect(100, 100) }); // 2px = 0.02 ratio

  // Starting in merge: moving to y=127 (1px past 128) stays merge; y=125.5 switches to before.
  const mergeTarget = resolveRailTarget(src, 150, dst);
  expect(mergeTarget.kind).toBe("merge");
  expect(resolveRailTarget(src, 127, dst, { lastTarget: mergeTarget }).kind).toBe("merge");
  expect(resolveRailTarget(src, 125.5, dst, { lastTarget: mergeTarget })).toMatchObject({
    kind: "reorder",
    position: "before",
  });

  // Starting in reorder before: moving to y=129 (1px past 128) stays before; y=130.5 switches to merge.
  const beforeTarget = resolveRailTarget(src, 110, dst);
  expect(beforeTarget.kind).toBe("reorder");
  expect(resolveRailTarget(src, 129, dst, { lastTarget: beforeTarget }).kind).toBe("reorder");
  expect(resolveRailTarget(src, 130.5, dst, { lastTarget: beforeTarget }).kind).toBe("merge");
});

test("non-writable playlist splits 50/50 for reorder and never offers merge", () => {
  const src = draggedPlaylist();
  const readOnly = hitPlaylist("followed", { writable: false });

  expect(resolveRailTarget(src, 149, readOnly)).toMatchObject({ kind: "reorder", position: "before" });
  expect(resolveRailTarget(src, 151, readOnly)).toMatchObject({ kind: "reorder", position: "after" });
});

test("different pin bands and filtered lists allow center merge without accidental reorder or unpin", () => {
  const pinnedSrc = draggedPlaylist("pin-src", { pinned: true });
  const unpinnedDst = hitPlaylist("dst", { pinned: false, writable: true });

  // Center 60% (120..180) offers merge
  expect(resolveRailTarget(pinnedSrc, 150, unpinnedDst)).toEqual({
    kind: "merge",
    playlistId: "dst",
    playlistName: "Playlist dst",
  });
  // Edges do NOT silently unpin or reorder
  expect(resolveRailTarget(pinnedSrc, 110, unpinnedDst)).toBeUndefined();
  expect(resolveRailTarget(pinnedSrc, 190, unpinnedDst)).toBeUndefined();

  // Filtered list disables reorder but still allows center merge onto writable playlists
  const unpinnedSrc = draggedPlaylist("src", { pinned: false });
  expect(resolveRailTarget(unpinnedSrc, 150, unpinnedDst, { filtered: true })).toEqual({
    kind: "merge",
    playlistId: "dst",
    playlistName: "Playlist dst",
  });
  expect(resolveRailTarget(unpinnedSrc, 110, unpinnedDst, { filtered: true })).toBeUndefined();
});

test("folder heading splits 25/50/25 and handles collapsed vs expanded bottom insertion", () => {
  const src = draggedPlaylist();
  const collapsedFolder = hitFolder("box", { collapsed: true, count: 2, firstChildKey: null, depth: 0, parent: null });

  expect(resolveRailTarget(src, 220, collapsedFolder, { canMoveIntoFolder: () => true })).toMatchObject({
    kind: "reorder",
    key: "folder:box",
    position: "before",
    parent: null,
    depth: 0,
  });
  expect(resolveRailTarget(src, 250, collapsedFolder, { canMoveIntoFolder: () => true })).toEqual({
    kind: "folder",
    folderId: "box",
    folderName: "Folder box",
  });
  expect(resolveRailTarget(src, 280, collapsedFolder, { canMoveIntoFolder: () => true })).toMatchObject({
    kind: "reorder",
    key: "folder:box",
    position: "after",
    parent: null,
    depth: 0,
  });

  // Expanded non-empty folder: bottom 25% inserts first inside the folder (before its first child)
  const expandedFolder = hitFolder("box", { collapsed: false, count: 2, firstChildKey: "playlist:first", depth: 0, parent: null });
  expect(resolveRailTarget(src, 280, expandedFolder, { canMoveIntoFolder: () => true })).toMatchObject({
    kind: "reorder",
    key: "playlist:first",
    position: "before",
    parent: "box",
    depth: 1,
    hoverKey: "folder:box",
    hoverPosition: "after",
  });
});

test("folder drags reject self-drop, descendant-drop, and playlist merge", () => {
  const tree = [
    { kind: "folder", id: "outer", children: [{ kind: "folder", id: "inner", children: [{ kind: "playlist", id: "p1" }] }] },
  ];
  expect(isFolderOrDescendant(tree, "outer", "outer")).toBe(true);
  expect(isFolderOrDescendant(tree, "outer", "inner")).toBe(true);
  expect(isFolderOrDescendant(tree, "inner", "outer")).toBe(false);

  const folderSrc = draggedFolder("outer");
  const isInside = (id) => isFolderOrDescendant(tree, "outer", id);

  // Self and descendant folder headings rejected
  expect(resolveRailTarget(folderSrc, 250, hitFolder("outer"), { isInsideDraggedFolder: isInside })).toBeUndefined();
  expect(resolveRailTarget(folderSrc, 250, hitFolder("inner"), { isInsideDraggedFolder: isInside })).toBeUndefined();
  // Playlist inside dragged folder rejected
  expect(resolveRailTarget(folderSrc, 150, hitPlaylist("p1", { parent: "inner" }), { isInsideDraggedFolder: isInside })).toBeUndefined();
  // Outside writable playlist gets 50/50 reorder, never merge
  expect(resolveRailTarget(folderSrc, 149, hitPlaylist("outside", { writable: true }))).toMatchObject({
    kind: "reorder",
    position: "before",
  });
  expect(resolveRailTarget(folderSrc, 151, hitPlaylist("outside", { writable: true }))).toMatchObject({
    kind: "reorder",
    position: "after",
  });
});

test("rejects self-drop, Liked Songs, saved-album merge, and no-op adjacent reorder slots", () => {
  const src = draggedPlaylist("same");
  expect(resolveRailTarget(src, 150, hitPlaylist("same"))).toBeUndefined();
  expect(resolveRailTarget(src, 150, { kind: "liked" })).toBeUndefined();

  // Saved album cannot merge, splits 50/50 reorder instead
  const albumSrc = draggedPlaylist("alb", { canMerge: false });
  expect(resolveRailTarget(albumSrc, 149, hitPlaylist("dst", { writable: true }))).toMatchObject({
    kind: "reorder",
    position: "before",
  });

  // Adjacent no-op slots detected cleanly
  const entries = [
    { kind: "playlist", key: "playlist:a", parent: null, pinned: false },
    { kind: "playlist", key: "playlist:b", parent: null, pinned: false },
    { kind: "playlist", key: "playlist:c", parent: null, pinned: false },
  ];
  const dragB = draggedPlaylist("b");
  expect(isRailReorderNoop(entries, dragB, "playlist:a", "after", null, false)).toBe(true);
  expect(isRailReorderNoop(entries, dragB, "playlist:c", "before", null, false)).toBe(true);
  expect(isRailReorderNoop(entries, dragB, "playlist:a", "before", null, false)).toBe(false);
  expect(isRailReorderNoop(entries, dragB, "playlist:c", "after", null, false)).toBe(false);
  // Cross-folder move is never a no-op
  expect(isRailReorderNoop(entries, draggedPlaylist("b", { parent: "f1" }), "playlist:a", "after", null, false)).toBe(false);
});

test("empty space below list moves folder items to top level or reorders top-level items to end", () => {
  const insideFolder = draggedPlaylist("p1", { parent: "box" });
  expect(
    resolveRailTarget(insideFolder, 500, { kind: "empty" }, { canMoveIntoFolder: (id) => id === null }),
  ).toEqual({ kind: "folder", folderId: null, folderName: "" });

  const topLevel = draggedPlaylist("p1", { parent: null });
  expect(
    resolveRailTarget(topLevel, 500, { kind: "empty" }, {
      lastTopLevelKey: "playlist:last",
      lastTopLevelBottomY: 480,
    }),
  ).toMatchObject({
    kind: "reorder",
    key: "playlist:last",
    position: "after",
    parent: null,
    atEnd: true,
    y: 480,
  });
});
