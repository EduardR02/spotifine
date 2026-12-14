import { expect, test } from "bun:test";
import { planPlaylistMerge } from "./playlist-merge.js";

const track = (id, extra = {}) => ({ id, uri: `spotify:track:${id}`, name: `Track ${id}`, ...extra });

test("keeps unique source tracks in exact source order and excludes tracks already in target", () => {
  const source = [track("a"), track("b"), track("c"), track("d")];
  const target = [track("b"), track("z"), track("d")];

  const plan = planPlaylistMerge(source, target);
  expect(plan).toEqual({
    urisToAdd: ["spotify:track:a", "spotify:track:c"],
    duplicateInTarget: 2,
    duplicateInSource: 0,
    skippedUnavailable: 0,
    sourceTotal: 4,
  });
});

test("deduplicates repeated tracks within the source playlist", () => {
  const source = [track("a"), track("b"), track("a"), track("c"), track("b"), track("a")];
  const target = [track("x")];

  const plan = planPlaylistMerge(source, target);
  expect(plan).toEqual({
    urisToAdd: ["spotify:track:a", "spotify:track:b", "spotify:track:c"],
    duplicateInTarget: 0,
    duplicateInSource: 3,
    skippedUnavailable: 0,
    sourceTotal: 6,
  });
});

test("skips unavailable, episode, local, and missing-URI entries cleanly", () => {
  const source = [
    track("ok1"),
    track("unavail", { unavailable: true }),
    { id: "ep1", uri: "spotify:episode:123456" },
    { id: "local1", uri: "spotify:local:artist:album:title:120" },
    { id: "blank", uri: "   " },
    { id: "prefix", uri: "spotify:track:" },
    null,
    track("ok2"),
  ];
  // Even an unavailable entry in target still counts as already present so we never duplicate it.
  const target = [track("ok2", { unavailable: true })];

  const plan = planPlaylistMerge(source, target);
  expect(plan).toEqual({
    urisToAdd: ["spotify:track:ok1"],
    duplicateInTarget: 1,
    duplicateInSource: 0,
    skippedUnavailable: 6,
    sourceTotal: 8,
  });
});

test("handles empty playlists and all-duplicate merges cleanly", () => {
  expect(planPlaylistMerge([], [track("a")])).toEqual({
    urisToAdd: [],
    duplicateInTarget: 0,
    duplicateInSource: 0,
    skippedUnavailable: 0,
    sourceTotal: 0,
  });

  expect(planPlaylistMerge([track("a"), track("b")], [track("b"), track("a")])).toEqual({
    urisToAdd: [],
    duplicateInTarget: 2,
    duplicateInSource: 0,
    skippedUnavailable: 0,
    sourceTotal: 2,
  });

  expect(planPlaylistMerge([track("a"), track("b")], [])).toEqual({
    urisToAdd: ["spotify:track:a", "spotify:track:b"],
    duplicateInTarget: 0,
    duplicateInSource: 0,
    skippedUnavailable: 0,
    sourceTotal: 2,
  });
});
