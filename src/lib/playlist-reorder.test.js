import { expect, test } from "bun:test";
import { occurrenceKeys } from "./occurrence-keys.js";
import { movePlaylistItem, rollbackPlaylistMoves, rebasePlaylistMoves } from "./playlist-reorder.js";

const row = (id, name = id) => ({ id, uri: `spotify:track:${id}`, added_at: 1, name });

function queueMove(rows, tokens, from, to) {
  movePlaylistItem(rows, from, to);
  movePlaylistItem(tokens, from, to);
  const after = to > from;
  return { from, to, token: tokens[to], neighbor: tokens[after ? to - 1 : to + 1], after };
}

test("rollback keeps acknowledged moves and restores the exact duplicate occurrences", () => {
  const a = row("a"), b = row("b"), c = row("c");
  const first = row("duplicate", "First"), second = row("duplicate", "Second");
  const rows = [first, a, second, b, c];
  const original = occurrenceKeys(rows), tokens = original.slice();
  queueMove(rows, tokens, 2, 0); // Acknowledged, so no longer pending.
  const failed = queueMove(rows, tokens, 0, 3);
  const unsent = queueMove(rows, tokens, 4, 1);

  const rollback = rollbackPlaylistMoves(rows, tokens, [failed, unsent]);
  expect(rollback.rows).toEqual([second, first, a, b, c]);
  expect(rollback.tokens).toEqual([original[2], original[0], original[1], original[3], original[4]]);
});

test("an authoritative match replays queued moves with the confirmed duplicate tokens", () => {
  const a = row("a"), b = row("b");
  const first = row("duplicate", "First"), second = row("duplicate", "Second");
  const rows = [first, a, second, b];
  const tokens = occurrenceKeys(rows);
  queueMove(rows, tokens, 2, 0);
  const fresh = rows.map((track) => ({ ...track }));
  const failed = queueMove(rows, tokens, 1, 2);
  const unsent = queueMove(rows, tokens, 0, 3);
  const confirmed = rollbackPlaylistMoves(rows, tokens, [failed, unsent]);

  const rebased = rebasePlaylistMoves(fresh, confirmed.tokens, [unsent]);
  expect(rebased.rows.map((track) => track.name)).toEqual(["First", "a", "b", "Second"]);
  expect(rebased.pending).toEqual([{ ...unsent, from: 0, to: 3 }]);
});

test("after a different authoritative order, ambiguous duplicates are not replayed but unique moves still are", () => {
  const a = row("a"), b = row("b"), c = row("c");
  const first = row("duplicate", "First"), second = row("duplicate", "Second");
  const rows = [first, a, second, b, c];
  const confirmed = occurrenceKeys(rows), tokens = confirmed.slice();
  const ambiguous = queueMove(rows, tokens, 0, 3);
  const unique = queueMove(rows, tokens, 0, 4);

  const rebased = rebasePlaylistMoves([b, first, a, second, c], confirmed, [ambiguous, unique]);
  expect(rebased.dropped).toBe(true);
  expect(rebased.rows).toEqual([b, first, second, c, a]);
  expect(rebased.pending).toEqual([{ ...unique, from: 2, to: 4 }]);
});
