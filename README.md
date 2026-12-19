# Foxium

Foxium is an independent Linux web browser written in Rust with Servo 0.8 and
GTK 4. It is a work in progress. The source tree and the evidence documents in
`docs/` record what works, what is partial, and what is still missing.

## What is in the tree

- A GTK 4 browser window with tabs, omnibox navigation, bookmarks, history,
  downloads, zoom, themes, settings, and a new-tab page.
- A separate engine host process (`foxium-host`) running Servo 0.8 with a typed
  control protocol.
- Page rendering, JavaScript, WebAssembly, WebGL 1, media playback through
  GStreamer and Media Source Extensions.
- Browser permissions, fullscreen, clipboard, notifications, and geolocation.
- Developer tools: console, HTML tree, styles, and network view.
- Chrome and Firefox extension loading from folders and packages, with partial
  Manifest V2 and Manifest V3 support, content scripts, isolated worlds, frame
  targeting, background scripts, and a worker-like MV3 service worker.
- Browser-wide and per-website sound mute without changing system sound.

Extension support is partial. See `docs/EXTENSION_COEXISTENCE.md` and
`docs/extension_update_5_results.md` for the exact limits. The next planned
work is in `docs/UPDATE_PLAN.md`.

## Build

Foxium is built on Linux with Rust 1.99 (edition 2024), Clang, CMake, Python 3,
X11, GTK 4, and the GStreamer development headers (`gstreamer-1.0`,
`gstreamer-app-1.0`, `gstreamer-video-1.0`, `gstreamer-play-1.0`). Some Servo
crates are vendored and patched in `vendor/`.

```sh
cargo build -p foxium-app
cargo build -p foxium-engine --bin foxium-host
```

Release binaries:

```sh
cargo build --release -p foxium-app -p foxium-engine --bins
```

The two binaries (`foxium` and `foxium-host`) belong in the same directory.

## Test

```sh
cargo test --workspace -- --test-threads=1
```

Run live checks with a disposable profile so the real profile is not touched:

```sh
XDG_DATA_HOME=/tmp/foxium-test/data \
XDG_CACHE_HOME=/tmp/foxium-test/cache \
./target/release/foxium
```

## Documentation

- `docs/AUDIO_MUTE_RESULTS.md` — browser and website mute.
- `docs/UPDATE_PLAN.md` — planned update sequence and exit conditions.
- `docs/G8_IMPLEMENTATION_ROADMAP.md` — engine and platform roadmap.
- `docs/EXTENSION_COEXISTENCE.md` — extension architecture and remaining limits.
- `docs/extension_update_5_results.md` — latest extension update.
- `docs/FOXIUM_DEVELOPMENT_SAFETY.md` — rules for safe changes.
- `docs/WORKFLOW.md` — build, test, and live-check workflow.

## License

Foxium is licensed under the Mozilla Public License 2.0. See `LICENSE`.
Vendored Servo crates keep their own licence files and notices.
