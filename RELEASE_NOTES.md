## Performance & responsiveness

- **Faster cold start:** Unblocked startup so the playback engine launches immediately while cached memberships, playback state, and listening history load in parallel.
- **Smoother playback & scrolling:** Moved the seek bar onto compositor-only WAAPI animations with a 1 Hz clock, decomposed persistent glass rims into thin 4-strip borders, unified scrolled top-bar and sticky header blur passes, and removed idle bottom scroll melts.
- **Lighter Canvas & artwork:** Removed the full-panel mask from Canvas video, downsampled the scrolled Now Playing details blur, unified cover CORS caching to eliminate double decodes, and added disk-cached resized thumbnails (`96px` / `320px`).
- **Leaner audio engine & DSP:** Kept decoded playback packets in recycled `f32` buffers with SIMD planar waveform decoding, removed the duplicate Tokio thread pool inside `librespot`, switched the real-time audio callback to slice rendering, and added AVX2+FMA / NEON paths for WSOLA and stereo resampling.
- **Less disk & IPC overhead:** Split playlist track caches into per-playlist files written off-lock, moved transport controls into a ~180-byte sidecar (avoiding full-queue rewrites and periodic `fsync`s), switched Track Editor waveforms to binary IPC, reused playlist queue receipts on Play/Shuffle, and committed audio cache downloads via atomic rename.

## Fixes

- Fixed hardware media keys skipping two tracks when the window was focused.
- Paused Track Editor preview animations while minimized on Windows.
- Clarified the error shown when Spotify refuses legacy audio keys on accounts without recent legacy Connect/librespot history.
