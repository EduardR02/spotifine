# AGENTS.md

## Why this exists

This is a personal Windows Spotify client built to be the music application its owner actually wants: fast, calm, reliable, controllable, and pleasant to use.

Mainstream clients must serve broad product goals. This project does not. It can optimize for one person, remove unwanted complexity, and treat playback quality, responsiveness, efficiency, and interface quality as first-class product features.

Performance matters because a music player runs continuously. Wasted CPU, memory, disk or network activity, avoidable latency, and UI jank are not minor implementation details; they directly make the product worse.

## Stack

- Rust is the base: the playback engine lives in `engine/`, and the Tauri shell in `src-tauri/`.
- The frontend is Svelte 5 in `src/`, built with Bun and Vite. Use Bun.

Common checks:

```text
bun run build
cargo test --locked -p renderer-dsp -p renderer-engine -p librespot-audio -p spotifine -- --test-threads=1
bun test
bun run build:local   # quick installer for trying a change on this machine
bun tauri build       # the release build
```

Native tests run serially: the audio and cache epochs are process-global. Build the frontend before running `spotifine` tests; both installer commands do it themselves.

`build:local` installs over the released app. It is optimized the same way but skips link-time optimization, so measure performance on a release build. Installers land in `target/local/bundle/nsis` and `target/release/bundle/nsis`.

CI pins Rust 1.101.0 in `.github/workflows/desktop.yml`; keep the local toolchain on the same version. When bumping it, push to `main` before tagging, which refills the build caches.

`dev/profile-app.ps1` measures the running app's own processes (CPU time and cycles, memory, I/O); its header explains the counters. Measure one controlled workload at a time; passive captures of normal use aren't comparable.

## Principles

- Correct observable behavior comes first.
- Prefer simple, direct implementations over speculative abstraction.
- Fix root causes. Do not hide failures or patch around a bad design.
- Keep hot paths genuinely cheap. Avoid unnecessary allocation, copying, polling, locking, serialization, and repeated work.
- Consider the whole system. Engine, process boundary, persistence, and UI behavior must agree end to end.
- Read the relevant code before changing it. The repository is the source of truth.
- Preserve a high bar for interface quality. For UI work, follow the frontend design skill and inspect the real surface when possible.
- Verify significant changes with observable evidence. Never claim a result that was not actually checked.
- Bounded delegation keeps file details with workers while the parent retains plan and judgment; lean parent context improves decision quality and cost.

## No backwards compatibility

There is no requirement to preserve old internal APIs, cache formats, persisted prototypes, or abandoned designs unless explicitly requested.

If something can be removed and done better, remove it. Migrate callers and delete the old path. Do not leave shims, aliases, deprecated exports, fallback implementations, or parallel systems “just in case.” Favor the cleanest current design over historical accidents.

Leave unrelated user work untouched.

## UI harness

`dev/ui-harness.html` runs the frontend in a browser. With `?real` it reads the owner's actual library from the running app instead of fixtures: quit the app, start `bun run dev --host 127.0.0.1` (a plain `bun run dev` binds only `::1`), run `bun dev/real-app.js`, then open `http://127.0.0.1:1420/dev/ui-harness.html?real`. Playback there is simulated and account writes are refused. That app copy opens a local debugging port any program can use to control it, so close it when done. Keep `dev/.real-cache/` (account data) out of commits and public screenshots.
