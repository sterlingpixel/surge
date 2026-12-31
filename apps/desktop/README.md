# Surge Desktop (Windows · macOS · Linux)

Lightweight desktop GUI built on **Tauri 2** (OS-native webview — no bundled
Chromium, ~8.8 MB release binary on Linux) linked directly against
`crates/surge-core`.

## Features
- **Zero-config nearby device list** (`mDNS` + UDP broadcast beacon) plus manual
  `ip:port` connect.
- **Drag-and-drop files & folders** (folder trees preserved, collision-safe saves,
  automatic reconnect & chunk-bitmap resume).
- **6-digit SAS pairing dialog** on first connection; one-click instant transfers
  thereafter.
- **Original-quality media casting** (sender & `<video>` HTTP Range receiver with
  instant seeking and zero transcoding).
- **Buffer-less screen mirror viewer** via `WebCodecs` (`VideoDecoder`) with full
  remote input forwarding: pointer touch/drag, mouse wheel scroll, keyboard keys,
  clipboard paste, right-click = `Back`, middle-click = `Home`, navigation bar,
  and immersive fullscreen.

## Build & Run
```bash
cd apps/desktop/src-tauri
cargo build --release
# Binary: apps/desktop/src-tauri/target/release/surge-desktop
```

On Debian/Ubuntu, install Tauri 2 system libraries first:
```bash
sudo apt-get install -y libwebkit2gtk-4.1-dev libappindicator3-dev librsvg2-dev patchelf
```
