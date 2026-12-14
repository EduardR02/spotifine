import { expect, test } from "bun:test";
import {
  activeLyricIndex,
  isInterludeText,
  lyricToPlaybackMs,
  nextLyricDelayMs,
  playbackToLyricMs,
} from "./lyrics.js";

const LINES = [
  { start_time_ms: 4_000, words: "Opening line" },
  { start_time_ms: 10_000, words: "Second line" },
  { start_time_ms: 10_000, words: "Overlapping timestamp line" },
  { start_time_ms: 18_500, words: "♪" },
  { start_time_ms: 25_000, words: "Final line" },
];

test("activeLyricIndex binary search handles empty, pre-first, exact boundaries, duplicates, and end", () => {
  expect(activeLyricIndex([], 5_000)).toBe(-1);
  expect(activeLyricIndex(LINES, 0)).toBe(-1);
  expect(activeLyricIndex(LINES, 3_999)).toBe(-1);
  expect(activeLyricIndex(LINES, 4_000)).toBe(0);
  expect(activeLyricIndex(LINES, 9_999)).toBe(0);
  // Duplicate timestamps resolve to the last line sharing that start_time_ms
  expect(activeLyricIndex(LINES, 10_000)).toBe(2);
  expect(activeLyricIndex(LINES, 18_499)).toBe(2);
  expect(activeLyricIndex(LINES, 18_500)).toBe(3);
  expect(activeLyricIndex(LINES, 25_000)).toBe(4);
  expect(activeLyricIndex(LINES, 999_999)).toBe(4);
});

test("nextLyricDelayMs computes exact wall-clock wait across 1x, 1.5x, 0.5x speeds and stops on last line", () => {
  // Pre-first line -> waits for line 0 at 4000ms
  expect(nextLyricDelayMs(LINES, -1, 1_000, 1)).toBe(3_000);
  expect(nextLyricDelayMs(LINES, -1, 1_000, 1.5)).toBe(2_000);
  expect(nextLyricDelayMs(LINES, -1, 1_000, 0.5)).toBe(6_000);

  // Mid-song
  expect(nextLyricDelayMs(LINES, 2, 12_500, 1)).toBe(6_000);
  expect(nextLyricDelayMs(LINES, 2, 12_500, 1.5)).toBe(4_000);
  expect(nextLyricDelayMs(LINES, 2, 12_500, 0.5)).toBe(12_000);

  // Tiny or overdue remaining time honors the minimum safety floor (25ms)
  expect(nextLyricDelayMs(LINES, 2, 18_495, 1)).toBe(25);
  expect(nextLyricDelayMs(LINES, 2, 19_000, 1)).toBe(25);

  // Final line -> no further timer needed
  expect(nextLyricDelayMs(LINES, 4, 26_000, 1)).toBeNull();
});

test("Track Edit cuts map compiled playback <-> source lyric coordinates and tighten next-line timers", () => {
  // Original track is 60s; cut removes 10s..20s (10s removed -> compiled duration 50s).
  const edit = { cuts: [{ start_ms: 10_000, end_ms: 20_000 }], loop_range: null };
  const originalDurationMs = 60_000;
  const wireDurationMs = 50_000;

  // Before the cut: identity mapping
  expect(playbackToLyricMs(8_000, edit, originalDurationMs, wireDurationMs)).toBe(8_000);
  expect(lyricToPlaybackMs(8_000, edit, originalDurationMs, wireDurationMs)).toBe(8_000);

  // At/after the cut seam (compiled 10_000 -> source 20_000; compiled 15_000 -> source 25_000)
  expect(playbackToLyricMs(10_000, edit, originalDurationMs, wireDurationMs)).toBe(20_000);
  expect(playbackToLyricMs(15_000, edit, originalDurationMs, wireDurationMs)).toBe(25_000);

  // Clicking a lyric line after the cut maps back to compiled seek time
  expect(lyricToPlaybackMs(25_000, edit, originalDurationMs, wireDurationMs)).toBe(15_000);
  // Clicking a lyric line inside the removed cut snaps to the seam
  expect(lyricToPlaybackMs(14_000, edit, originalDurationMs, wireDurationMs)).toBe(10_000);

  // Timer from source 8_000 (line 0) across the 10_000..20_000 cut to line 4 at source 25_000:
  // Compiled distance is 15_000 - 8_000 = 7_000ms (not 17_000ms!).
  const sparseLines = [
    { start_time_ms: 4_000, words: "Before cut" },
    { start_time_ms: 25_000, words: "After cut" },
  ];
  expect(
    nextLyricDelayMs(sparseLines, 0, 8_000, 1, { edit, originalDurationMs, wireDurationMs }),
  ).toBe(7_000);
  expect(
    nextLyricDelayMs(sparseLines, 0, 8_000, 2, { edit, originalDurationMs, wireDurationMs }),
  ).toBe(3_500);

  // Trailing lyric lines inside an outro cut clamped at the compiled end return null (no 25ms spin).
  const outroCut = { cuts: [{ start_ms: 50_000, end_ms: 60_000 }], loop_range: null };
  const outroLines = [
    { start_time_ms: 45_000, words: "Last audible line" },
    { start_time_ms: 55_000, words: "Cut outro line" },
  ];
  expect(
    nextLyricDelayMs(outroLines, 0, 50_000, 1, { edit: outroCut, originalDurationMs: 60_000, wireDurationMs: 50_000 }),
  ).toBeNull();
});

test("isInterludeText recognizes musical symbols and blank lines while keeping real lyrics", () => {
  expect(isInterludeText("♪")).toBe(true);
  expect(isInterludeText(" ♫ ♪ ")).toBe(true);
  expect(isInterludeText("...")).toBe(true);
  expect(isInterludeText("   ")).toBe(true);
  expect(isInterludeText("")).toBe(true);
  expect(isInterludeText("City lights dissolve into the rain")).toBe(false);
  expect(isInterludeText("Oh ♪ yeah")).toBe(false);
});
