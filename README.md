# Surge

**Surge** is a cross-platform local file-transfer, media-casting, and low-latency
screen-mirroring suite powered by a single async **Rust + QUIC** engine
(`surge-core`), combining the best of AirDrop, LocalSend, Send Anywhere, Xender,
Quick Share, and `scrcpy`.

It provides **GUI apps** (Windows, macOS, Linux, Android, Android TV, iOS), a
full **CLI** (`surge`), and **programmatic APIs** (Rust crate, C ABI, Python
bindings, Rust JNI bridge, and a local HTTP/NDJSON daemon).

---

## Highlights

- **Multi-Gbps QUIC Transfers (`quinn` + BBR):** 4 parallel unidirectional data
  streams, 4 MiB chunks, positional `pwrite`/`seek_write` I/O, end-to-end BLAKE3
  verification, and atomic file renames — **364 MB/s (2.91 Gbit/s)** on 2.15 GB
  with **~53 MB RSS per endpoint**.
- **Seamless Discovery & Drop-Proof Resilience:** Dual `mDNS` (`_surge._udp.local.`)
  + UDP broadcast beacon (port `47801`). QUIC 2 s keepalives, connection migration
  across IP/network changes, automatic reconnect, and `.surge-part` chunk-bitmap
  resume ensure interrupted transfers continue where they left off without
  re-sending completed chunks.
- **Zero-Trust Pairing, Zero-Hassle Thereafter:** Mutual TLS 1.3 with device IDs
  derived from `BLAKE3(cert DER)`. First-time connections display a symmetric
  6-digit SAS code on both screens; once accepted, peers are remembered for
  instant transfers.
- **Zero-Transcode Media Casting:** Streams byte ranges over QUIC directly into a
  loopback HTTP Range server (`127.0.0.1:<port>/media`) consumed by native players
  (`mpv`, `<video>`, `ExoPlayer`, `AVPlayer`) — original 4K quality and instant
  seeking with zero buffering overhead.
- **Buffer-Less Screen Mirroring & Remote Control:** Hardware-encoded H.264/HEVC/AV1
  access units pushed with zero jitter buffer (present-ASAP, stale-frame drop +
  automatic IDR sync request) and normalized (`0.0..=1.0`) touch, scroll, keyboard,
  navigation, and clipboard control back to the source.

---

## Repository Layout

```
crates/
  surge-core/     Shared async Rust engine (identity, discovery, QUIC transport,
                  pairing/trust, parallel resumable transfers, media & screen cast)
  surge-cli/      `surge` CLI + `surge api` HTTP/NDJSON daemon + `surge bench`
  surge-ffi/      C ABI (`libsurge_ffi.{so,dylib,dll,a}` + `include/surge.h`)
  surge-android/  Rust JNI bridge (`libsurge_android.so`) with zero-copy ByteBuffers
bindings/
  python/         Zero-dependency Python `ctypes` client (`surge.py`)
apps/
  desktop/        Tauri 2 GUI app for Windows, macOS, and Linux (~8.8 MB binary)
  android/        Kotlin + Jetpack Compose + MediaProjection/MediaCodec + AccessibilityService
  android-tv/     10-foot Leanback receiver + Media3 ExoPlayer + MediaCodec + D-pad control
  ios/            SwiftUI + VideoToolbox + AVPlayer + ReplayKit Broadcast Extension
```

---

## Quickstart

### 1. CLI (`surge`)
```bash
cargo build --release -p surge-cli

# Start receiving files, media casts, and screen mirrors
./target/release/surge listen --dir ~/Downloads/Surge

# Discover nearby devices on Wi-Fi / Ethernet
./target/release/surge devices

# Send files and entire folder trees (by device name, ID prefix, or ip:port)
./target/release/surge send ./4k-video.mkv ./photos/ --to "Living Room TV"

# Cast a video file in original quality with instant seek
./target/release/surge cast ./4k-video.mkv --to "Living Room TV"

# Mirror this desktop screen (60 fps, low-latency H.264 via ffmpeg)
./target/release/surge mirror --to "Living Room TV" --fps 60 --kbps 12000

# Run the built-in end-to-end loopback benchmark
./target/release/surge bench --size 2G
```
*(Tip: To run two CLI instances on the same machine, give one a separate identity
directory via `SURGE_CONFIG_DIR=/tmp/surge-2`.)*

### 2. Desktop GUI (Tauri 2 — Linux / Windows / macOS)
```bash
cd apps/desktop/src-tauri
cargo build --release
# Launch: apps/desktop/src-tauri/target/release/surge-desktop
```

### 3. Local HTTP + NDJSON API (`surge api`)
```bash
SURGE_API_TOKEN=secret ./target/release/surge api --listen 127.0.0.1:47880

curl -H "Authorization: Bearer secret" http://127.0.0.1:47880/v1/info
curl -H "Authorization: Bearer secret" http://127.0.0.1:47880/v1/peers
curl -N -H "Authorization: Bearer secret" http://127.0.0.1:47880/v1/events
curl -X POST -H "Authorization: Bearer secret" \
     -H "Content-Type: application/json" \
     -d '{"to":"Living Room TV","paths":["/path/to/file.mkv"]}' \
     http://127.0.0.1:47880/v1/send
```

### 4. Python (`bindings/python/surge.py`)
```bash
cargo build --release -p surge-ffi
PYTHONPATH=bindings/python python3 -c '
from surge import Surge
with Surge(name="py") as s:
    print(s.info())
    print(s.peers())
'
```

### 5. Embeddable Rust Crate (`surge-core`) & C ABI (`surge-ffi`)
- **Rust:** `let s = surge_core::service::Surge::start(SurgeConfig::default()).await?;`
- **C / Swift / Go / C#:** Include `crates/surge-ffi/include/surge.h` and link
  `libsurge_ffi`.

---

## Benchmarks

End-to-end `surge bench` on a 4-vCPU Linux VM (both sender and receiver in one
process over loopback — includes TLS 1.3 encryption, QUIC transport, file reads,
positional writes, and full BLAKE3 read-back integrity verification):

| Workload | Throughput | CPU Time (tx + rx) | Combined Peak RSS | Binary Sizes |
|---|---|---|---|---|
| **2.15 GB (`TMPDIR=/dev/shm`, default MTU 1452)** | **364 MB/s (2.91 Gbit/s)** | **14.20 s** | **105.7 MB (~53 MB/side)** | `surge`: 5.2 MB |
| **1.07 GB (`TMPDIR=/dev/shm`, default MTU 1452)** | **353 MB/s (2.83 Gbit/s)** | **7.07 s** | **103.7 MB** | `libsurge_ffi.so`: 4.1 MB |
| **2.15 GB (overlay disk `/tmp`)** | **242 MB/s (1.93 Gbit/s)** | **22.75 s** | **103.8 MB** | `surge-desktop`: 8.8 MB |

---

## Platform Status

| Platform | Target / App | Status | Notes |
|---|---|---|---|
| **Linux (`x86_64`)** | `surge` CLI, `surge-desktop` (Tauri 2), `libsurge_ffi.so`, Python | **Built & runtime-tested** | 25 workspace tests + CLI/API/Python smoke tests passing |
| **Windows (`x86_64`)** | `surge.exe` (4.9 MB), `surge_ffi.dll` (5.1 MB), `apps/desktop` | **Cross-compiled (`mingw-w64`)** | Tauri `.msi`/`.exe` installer builds natively on Windows CI |
| **Android (`arm64-v8a`)** | `libsurge_android.so` (3.6 MB) + `apps/android` | **JNI `.so` cross-compiled (NDK r28c); Kotlin app ready** | Hardware `MediaProjection` + `MediaCodec` + `AccessibilityService` |
| **Android TV (`arm64-v8a`)** | `libsurge_android.so` (3.6 MB) + `apps/android-tv` | **JNI `.so` cross-compiled (NDK r28c); Leanback app ready** | `LEANBACK_LAUNCHER` + `ExoPlayer` + `MediaCodec` + D-pad control |
| **macOS (`arm64`/`x86_64`)** | `surge`, `apps/desktop`, `libsurge_ffi.dylib` | **Source & build scripts ready** | Requires macOS toolchain to link Cocoa/WebKit |
| **iOS / iPadOS (`arm64`)** | `apps/ios` + `build-xcframework.sh` | **SwiftUI + VideoToolbox + ReplayKit sources ready** | Requires macOS + Xcode; outbound iOS screen cast is view-only (OS restriction) |
