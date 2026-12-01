const WAVEFORM_IPC_MAGIC = 0x46574653; // "SFWF" little-endian
const utf8Decoder = new TextDecoder();

export function decodeTrackWaveform(input) {
  if (!(input instanceof ArrayBuffer) && !ArrayBuffer.isView(input)) {
    throw new Error("The waveform response was invalid.");
  }
  const bytes = input instanceof ArrayBuffer
    ? new Uint8Array(input)
    : new Uint8Array(input.buffer, input.byteOffset, input.byteLength);
  if (bytes.byteLength < 16) throw new Error("The waveform payload was truncated.");
  const view = new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength);
  if (view.getUint32(0, true) !== WAVEFORM_IPC_MAGIC) {
    throw new Error("The waveform response header was invalid.");
  }
  const duration = view.getUint32(4, true);
  const binCount = view.getUint32(8, true);
  const interval = view.getUint16(12, true);
  const trackIdLen = view.getUint16(14, true);
  const peaksOffset = (16 + trackIdLen + 3) & ~3;
  if (interval !== 1 || peaksOffset > bytes.byteLength) {
    throw new Error("The waveform response was invalid.");
  }
  if (bytes.byteLength - peaksOffset !== binCount * 4) {
    throw new Error("The waveform payload was truncated.");
  }
  const trackId = utf8Decoder.decode(bytes.subarray(16, 16 + trackIdLen));
  const absoluteOffset = bytes.byteOffset + peaksOffset;
  const peaks = (absoluteOffset & 1) === 0
    ? new Int16Array(bytes.buffer, absoluteOffset, binCount * 2)
    : new Int16Array(bytes.slice(peaksOffset).buffer);
  return { track_id: trackId, duration_ms: duration, interval_ms: interval, bin_count: binCount, peaks };
}

// Index only complete blocks; the next finer level always has the exact tail.
function summarize16(pairs, count) {
  const blocks = new Int16Array(Math.floor(count / 16) * 2);
  for (let dst = 0; dst < blocks.length; dst += 2) {
    let low = 32767, high = -32768;
    const end = (dst + 2) * 16;
    for (let i = dst * 16; i < end; i += 2) {
      low = Math.min(low, pairs[i]);
      high = Math.max(high, pairs[i + 1]);
    }
    blocks[dst] = low;
    blocks[dst + 1] = high;
  }
  return blocks;
}

export function indexWaveform(waveform) {
  const peaks = waveform?.peaks;
  const count = Math.min(Number(waveform?.bin_count) || 0, peaks ? Math.floor(peaks.length / 2) : 0);
  if (!count) return null;
  const interval = Math.max(1, Number(waveform.interval_ms) || 1);
  const blocks16 = summarize16(peaks, count);
  const blocks256 = summarize16(blocks16, blocks16.length / 2);
  return { peaks, count, interval, blocks16, blocks256 };
}

export function traceWaveform(context, index, width, center, start, end) {
  const { peaks, count, interval, blocks16, blocks256 } = index;
  const span = end - start;
  for (let x = 0; x < width; x++) {
    const from = Math.min(count - 1, Math.max(0, Math.floor((start + (x / width) * span) / interval)));
    const to = Math.min(count, Math.max(from + 1, Math.ceil((start + ((x + 1) / width) * span) / interval)));
    let low = 32767, high = -32768, bin = from;
    if (to - from >= 16) {
      for (; bin & 15; bin++) {
        low = Math.min(low, peaks[bin * 2]);
        high = Math.max(high, peaks[bin * 2 + 1]);
      }
      for (; (bin & 255) && bin + 16 <= to; bin += 16) {
        const i = (bin >>> 4) * 2;
        low = Math.min(low, blocks16[i]);
        high = Math.max(high, blocks16[i + 1]);
      }
      for (; bin + 256 <= to; bin += 256) {
        const i = (bin >>> 8) * 2;
        low = Math.min(low, blocks256[i]);
        high = Math.max(high, blocks256[i + 1]);
      }
      for (; bin + 16 <= to; bin += 16) {
        const i = (bin >>> 4) * 2;
        low = Math.min(low, blocks16[i]);
        high = Math.max(high, blocks16[i + 1]);
      }
    }
    for (; bin < to; bin++) {
      low = Math.min(low, peaks[bin * 2]);
      high = Math.max(high, peaks[bin * 2 + 1]);
    }
    context.moveTo(x + 0.5, center - (high / 32768) * (center - 5));
    context.lineTo(x + 0.5, center - (low / 32768) * (center - 5));
  }
}
