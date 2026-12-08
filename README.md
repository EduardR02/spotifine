# Spotifine

Spotify for Windows and macOS, without the bloat.

I built it because the official desktop app used more CPU than a music player
has any business using. On my liquid-cooled Ryzen 9 5950X it would push the
CPU to 80 °C, hotter than all-core benchmarks get it, and every time a song
started the fans spun up loud enough to hear through open-back headphones.

By now it covers the essentials of the official app, without the bloat,
and adds some quality-of-life improvements:

- Random shuffle
- Skip selected playlist tracks during normal playback
- Playback speed controls
- Cut out or loop parts of a song
- Open Spotify links directly in the app
- Play an artist’s discography continuously

<p align="center">
  <img src="docs/now-playing.png" alt="A playlist with a video Canvas in the Now Playing panel" width="900">
  <br>
  <sub>The background takes its color from the playing Canvas or album cover. Close the right panel for a compact, darker layout that keeps the adaptive background.</sub>
</p>

## Install

The [download page](https://eduardr02.github.io/spotifine/) picks the right
file for your computer.

You need a Spotify Premium account. On first launch the app opens the Spotify
login in your browser.

- **Windows:** download `Spotifine-windows-x64-setup.exe` from
  [Releases](../../releases) and run it.
- **macOS 14+ (Apple Silicon):** install with Homebrew (`brew install --cask eduardr02/tap/spotifine`),
  or download `Spotifine-macos-arm64.zip` from [Releases](../../releases),
  extract `Spotifine.app`, and open it. The app is ad-hoc signed, not notarized,
  so Gatekeeper may ask you to approve it. Only do that for builds you trust.

Spotifine checks for updates once a day while running. When a new version is
available, a download button appears next to Settings to install it and restart.
You can also check manually in Settings.

## Playback engines

Spotifine can play music through two different engines, switchable anytime in
**Settings → Playback engine**:

- **Built-in (default):** Plays 320 kbps audio directly inside Spotifine (via
  [librespot](https://github.com/librespot-org/librespot)). Works right away
  with no extra setup, and because Spotifine decodes the audio itself, it
  supports playback speed (0.5×–4×), cutting or looping parts of a song, and
  Spotifine's own volume normalization toggle.
- **Spotify Soloist:** Spotify's own official playback engine. It supports
  **Lossless** audio (up to 24-bit/44.1 kHz FLAC), which the built-in engine
  cannot do. It is also the fallback if Spotify blocks `librespot` playback on
  your account (which happens on some newer or recently migrated accounts). If
  you don't care about playback speed or song cuts/loops, Soloist is a good
  choice just for lossless audio.

Spotifine keeps control of your queue, shuffle, skipped playlist tracks, and
**Resume queue** on both engines. Because Soloist
handles decoding and output itself, playback speed and song cuts/loops only work
on the built-in engine, and Soloist's audio quality (320 kbps vs Lossless) and
volume normalization follow your official Spotify app's Spotify Connect
settings. Soloist also reports plays to Spotify directly as an official Connect
device; Spotifine turns off its own Spotify reporting while Soloist is active so
plays aren't counted twice.

To switch to **Spotify Soloist**:

1. Open **Settings → Playback engine** and choose **Spotify Soloist**.
2. Create a personal Soloist API key in the
   [Spotify developer dashboard](https://developer.spotify.com/dashboard) and
   paste it into Settings (stored in your OS credential store). Spotifine
   downloads Soloist directly from Spotify and updates it when builds expire.
3. Open the official Spotify app once and pick **Spotifine** in the device
   picker to link your account. After that, Soloist remembers the session.

## Not affiliated with Spotify

This is an unofficial client with no connection to Spotify AB. "Spotify" is
their trademark and is used here only to say what this connects to.

Running an unofficial client very likely breaks Spotify's Terms of Use. This one
authenticates as a desktop client and uses internal endpoints that aren't part of
the public Web API, so it can get your account suspended. It needs your own
Premium account and gives you nothing you aren't already paying for. Your call.
No audio, metadata or artwork ships with this repository.

## Features

Playlists, albums, artist pages, search, the queue, credits, radio, profiles and
audio podcasts. The pages only contain the music parts. An artist page has the
discography, popular tracks, bio, monthly listeners and top cities. No merch, no
concert tickets, no AI DJ, no home feed, no video podcasts or audiobooks.

The interface is frosted glass lit by whatever is playing: a still haze taken
from the song's Canvas or cover. It changes with the song and costs nothing
while the song plays.

Audio is gapless — 320 kbps on the built-in engine, or up to Lossless with
Spotify Soloist. Media keys work when the app isn't focused, and
it shows up in Windows Quick Settings and on the lock screen. Played songs are
cached locally, so replaying them uses no network (the built-in engine also marks
cached tracks in playlists). When the system's audio output
changes, playback follows it. It can launch at login, minimized if you want.
On Windows, turn on **Minimize to tray** in Settings to move the minimized
window out of the taskbar. Click the tray icon to reopen it; Close still quits.

Playlists can be created, renamed, deleted, pinned, and organized in folders.
Songs can be added or reordered by drag and drop, cleaned up in bulk by rules
(artist, album, title, length) with a preview of what goes, and browsed with
Spotify's playlist recommendations underneath.

On **This computer**, **Resume queue** in a playlist picks up the suspended run
at the same song and position, with the same remaining shuffle order. The last
10 playlist runs are kept per account, including across restarts. When
playlist changes can be verified, removed songs drop out of the saved run;
added songs wait for a fresh run.

Some extra things I added because we control playback here:

- Paste a shared Spotify link (song, album, artist, playlist, podcast, episode
  or profile) into search, and it opens here instead of the web player.
- Cut a section out of a song, or loop an exact range. Set per playlist, edited
  in a waveform view.
- Playback speed from 0.5× to 4×.
- Listening history for playback through the built-in engine on this computer,
  kept locally. Spotify's listening history is not imported.
- A mark on songs that are already in the local audio cache.

The built-in engine reports listening activity to Spotify by default. You can
turn that reporting off in Settings (**Listening history & personalization**)
without affecting local history. Soloist reports directly to Spotify and does
not add plays to Spotifine's local history.

Canvas, the short looping video some songs have, is an account setting on
Spotify's side. Spotifine shows it whenever it's on for your account.

Drag the left edge of the now-playing panel to resize it. The width is
remembered; double-click the edge to reset it.

Right-click the player bar to show or hide its speed controls, mute button,
cover artwork, title and artist, or library checkmark/heart.

### Likes, follows and devices

Without any setup, Spotifine can read your Liked Songs, the artists you follow
and your saved podcasts, but can't change them. To like songs, follow artists
and people, and play on your other devices, connect a Spotify developer app of
your own. It's free, takes two minutes, and is a second
authorization for the same account, not another account.

1. Open the [Spotify developer dashboard](https://developer.spotify.com/dashboard),
   log in with your Premium account, and choose **Create app**.
2. Give it any name and description. Under **Redirect URIs**, add
   `http://127.0.0.1:5589/personal-api/callback`. Under the APIs you plan to
   use, tick **Web API**. Accept the terms and save.
3. Open the app's settings, copy its **Client ID** and paste it into
   Spotifine's Settings. Only the Client ID: never the Client Secret.
4. Choose **Connect**. Spotify asks you, in the browser, to allow access to
   your library and follows.
5. To play on other devices, choose **Allow** next to device access. Spotify
   asks once more, for permission to see and control your playback.

The player bar then shows a device button. Your queue stays in charge on the
other device, and that device's own controls work with it. Other devices play
Spotify's original audio, so playback speed and song edits only apply on the
built-in engine on this computer.

## Limitations

Windows and macOS 14 or later only, and you need Spotify Premium. If Spotify
blocks the built-in engine on your account — or if you want lossless audio —
switch **Playback engine** to **Spotify Soloist** in Settings (see
[Playback engines](#playback-engines)).

## Building

You need [Rust](https://rustup.rs) and [Bun](https://bun.sh). Build on the OS
you intend to run. Cargo compiles every dependency from source, so the build
directory ends up several GB. On macOS, install the Xcode Command Line Tools
(`xcode-select --install`) and use macOS 14 or later.

```bash
bun install
bun tauri build
```

The installer lands in `target/release/bundle/nsis/` on Windows, and the app in
`target/release/bundle/macos/` on macOS. For development, build the playback
engine once with `bun run build:engine`, then run `bun tauri dev`. Pushing a
`vX.Y.Z` tag runs the [release workflow](../../actions/workflows/release.yml)
to build, test, sign, and publish both platforms.

Your login and caches stay on your computer, under `%LOCALAPPDATA%\Spotifine`
on Windows or `~/Library/Application Support/Spotifine` on macOS. The
developer-app authorization is kept in the system's credential store. Neither
sign-in gives this project your Spotify password.

## How it works

It has to be cheap to run while sitting open all day, so a few things follow
from that. While nothing plays, it does nothing: the sound device is closed and
no timers tick. Minimized, the visuals stop and only the music keeps going. The
playhead is animated with a transform instead of a width, so it doesn't force
layout on every tick. Long lists are virtualized. The glass doesn't re-blur the
window as things move: the haze is rendered once per song on the GPU, and the
panes show a pre-frosted copy of it.

The Tauri app runs the playback engine in-process, without serializing state
between a shell and a separate engine process. `engine/` wraps
[librespot](https://github.com/librespot-org/librespot) and handles playback,
while `src-tauri/` serves the Svelte frontend and integrates with the OS.

The audio path has its own resampler. Spotify decodes at 44.1 kHz and most
Windows devices run at 48 kHz, and librespot's stock conversion comes out about
half a percent slow and slightly flat. This one converts exactly, and tests pin
both the timing and the quality.

Tauri and a web frontend are an odd pick for this. I used them because the UI
needed the most iteration and HTML and CSS were much faster to work in.
Rewriting the frontend lower-level would be straightforward to hand to agents
now, but it's already light enough that I'd rather keep it easy to change.

| Path         | What's in it                                                |
| ------------ | ----------------------------------------------------------- |
| `engine/`    | Playback engine: librespot, audio pipeline, browse, history  |
| `src-tauri/` | Tauri app: engine host, caches, commands, OS integration     |
| `src/`       | Svelte 5 frontend                                            |
| `dev/`       | Development harnesses and build helpers                      |

`AGENTS.md` has the conventions the code follows, and is a better starting point
than this file if you want to change something.

## On the code

Nearly all of it was written by AI agents. The decisions about what to build and
how weren't left to them, and plenty of it got thrown out and redone.

It's an easy codebase to extend. If Spotify is missing something you want, point
an agent at it.

## Issues and suggestions

Bug reports and suggestions are welcome. For now, rather than pull requests,
I'd prefer [issues](../../issues) as prompt requests.

## License

MIT, see [LICENSE](LICENSE). Covers the code here and nothing belonging to
Spotify AB.
