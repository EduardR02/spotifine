import { expect, test } from "bun:test";
import { decodeTrackWaveform, indexWaveform, traceWaveform } from "./track-waveform.js";

test("binary SFWF waveform frames decode zero-copy into Int16Array peaks and reject invalid inputs", () => {
  const trackId = "track123";
  const trackIdBytes = new TextEncoder().encode(trackId);
  const peaksOffset = (16 + trackIdBytes.length + 3) & ~3;
  const binCount = 2;
  const buf = new ArrayBuffer(peaksOffset + binCount * 4);
  const view = new DataView(buf);
  const bytes = new Uint8Array(buf);
  bytes.set([0x53, 0x46, 0x57, 0x46], 0); // "SFWF"
  view.setUint32(4, 2, true);
  view.setUint32(8, binCount, true);
  view.setUint16(12, 1, true);
  view.setUint16(14, trackIdBytes.length, true);
  bytes.set(trackIdBytes, 16);
  view.setInt16(peaksOffset, -32768, true);
  view.setInt16(peaksOffset + 2, 32767, true);
  view.setInt16(peaksOffset + 4, -28108, true);
  view.setInt16(peaksOffset + 6, -2, true);

  const decoded = decodeTrackWaveform(buf);
  expect(decoded.track_id).toBe(trackId);
  expect(decoded.duration_ms).toBe(2);
  expect(decoded.interval_ms).toBe(1);
  expect(decoded.bin_count).toBe(2);
  expect(decoded.peaks.buffer).toBe(buf);
  expect(decoded.peaks).toEqual(new Int16Array([-32768, 32767, -28108, -2]));
  expect(() => decodeTrackWaveform(buf.slice(0, buf.byteLength - 2))).toThrow("truncated");
  expect(() => decodeTrackWaveform(null)).toThrow("invalid");
  const badHeader = buf.slice(0);
  new Uint8Array(badHeader)[0] = 0;
  expect(() => decodeTrackWaveform(badHeader)).toThrow("header");
});

function recordPath(width) {
  const coordinates = new Float64Array(width * 4);
  let i = 0;
  function point(x, y) { coordinates[i++] = x; coordinates[i++] = y; }
  return { coordinates, moveTo: point, lineTo: point };
}

function checkPath(waveform, index, width, center, start, end) {
  const actual = recordPath(width), expected = recordPath(width);
  traceWaveform(actual, index, width, center, start, end);
  const count = Math.min(waveform.bin_count, Math.floor(waveform.peaks.length / 2));
  const interval = waveform.interval_ms;
  const clamp = (n, min, max) => Math.min(max, Math.max(min, n));
  for (let x = 0; x < width; x++) {
    const from = clamp(Math.floor((start + (x / width) * (end - start)) / interval), 0, count - 1);
    const to = clamp(Math.ceil((start + ((x + 1) / width) * (end - start)) / interval), from + 1, count);
    let low = 32767, high = -32768;
    for (let bin = from; bin < to; bin++) {
      low = Math.min(low, waveform.peaks[bin * 2]);
      high = Math.max(high, waveform.peaks[bin * 2 + 1]);
    }
    expected.moveTo(x + 0.5, center - (high / 32768) * (center - 5));
    expected.lineTo(x + 0.5, center - (low / 32768) * (center - 5));
  }
  expect(actual.coordinates).toEqual(expected.coordinates);
}

test("intervals crossing 16/256 boundaries never borrow extrema from neighboring bins", () => {
  const count = 1043;
  const peaks = new Int16Array(count * 2);
  for (let bin = 0; bin < count; bin++) {
    peaks[bin * 2] = -30000 + 23 * bin;
    peaks[bin * 2 + 1] = 500 + 17 * bin;
  }
  const waveform = { peaks, bin_count: count, interval_ms: 1 };
  for (const spiked of [false, true]) {
    if (spiked) {
      for (const bin of [15, 32, 254, 257, 511, 512, 769, 1024, count - 1]) {
        peaks[bin * 2 + (bin & 1)] = (bin & 1) ? 32767 : -32768;
      }
    }
    const index = indexWaveform(waveform);
    for (const start of [0, 1, 14, 15, 16, 17, 239, 254, 255, 256, 257, 1009, 1024, 1042]) {
      for (const length of [1, 15, 16, 17, 30, 31, 32, 240, 255, 256, 257, 271, 512, 1043]) {
        checkPath(waveform, index, 1, 100, start, start + length);
      }
    }
  }
});

test("overview and panned fractional zooms match raw paths on a four-minute envelope", () => {
  const count = 240013;
  const peaks = new Int16Array(count * 2);
  let noise = 9;
  for (let bin = 0; bin < count; bin++) {
    noise = (Math.imul(noise, 1664525) + 1013904223) >>> 0;
    const offset = (bin % 27001) - 13000;
    peaks[bin * 2] = offset - (noise & 8191);
    peaks[bin * 2 + 1] = offset + (noise >>> 19);
  }
  const waveform = { peaks, bin_count: count, interval_ms: 1 };
  const index = indexWaveform(waveform);
  expect(index.peaks).toBe(peaks);
  expect(index.blocks16.length).toBe(2 * Math.floor(count / 16));
  expect(index.blocks256.length).toBe(2 * Math.floor(count / 256));
  checkPath(waveform, index, 641, 18, 0, count);
  checkPath(waveform, index, 965, 117.5, 0, count);
  checkPath(waveform, index, 731, 117.5, 137.875, 125678.125);
  checkPath(waveform, index, 731, 117.5, 14327.25, 25906.625);
  checkPath(waveform, index, 965, 117.5, count - 250, count);
});

test("empty input has no index; partial last blocks and shorter buffers are not zero padded", () => {
  expect(indexWaveform(null)).toBeNull();
  expect(indexWaveform({ peaks: new Int16Array(), bin_count: 0 })).toBeNull();
  for (const count of [1, 15, 16, 17, 255, 256, 257, 273]) {
    const peaks = new Int16Array(count * 2);
    for (let bin = 0; bin < count; bin++) {
      peaks[bin * 2] = bin === count - 1 ? -32000 : -128;
      peaks[bin * 2 + 1] = bin === count - 1 ? -1 : -16;
    }
    for (const declared of [count, count + 19, Math.max(1, count - 2)]) {
      const waveform = { peaks, bin_count: declared, interval_ms: 1 };
      const index = indexWaveform(waveform);
      checkPath(waveform, index, 1, 33, 0, count + 22);
      checkPath(waveform, index, 3, 33, count - 4.25, count + 22);
    }
  }
});
