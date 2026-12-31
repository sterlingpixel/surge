# Surge — Design

## Intent
One app, on every major OS (Windows, macOS, Linux, Android, iOS, Android TV, and
others where feasible), that combines the best of AirDrop, Send Anywhere, Xender,
Quick Share, LocalSend and scrcpy:

1. **File transfer**: any device to any device, as fast as the link allows.
2. **Casting**: mirror the whole phone/desktop screen, or cast a single media file,
   to any other device. Sharp fullscreen output, no buffering, and full remote
   control where the OS permits it.
3. **Every workflow**: native/lightweight **GUI apps**, a full **CLI**, and
   **programmatic APIs** (embeddable Rust crate, C ABI, Python bindings, JNI bridge,
   and a local HTTP/NDJSON daemon).

It has to beat the competition on speed, CPU and memory use. Connecting should be
seamless and drops should go unnoticed.

## Goals
- Zero-config discovery on the LAN (`mDNS` + UDP broadcast beacon fallback).
  One-time 6-digit SAS pairing, then trusted devices connect without asking again.
- Throughput close to line rate on Wi-Fi 6/7 and multi-gigabit Ethernet, with low
  CPU and ~50 MB RSS per endpoint.
- Transfers survive Wi-Fi blips, IP changes and app restarts (QUIC keepalive,
  connection migration, auto-reconnect, and chunk-bitmap resume).
- End-to-end TLS 1.3 encryption on every connection, with no accounts and no cloud
  needed for LAN use.
- One shared Rust engine (`surge-core`), with thin native/Tauri shells per platform.
- Zero-jitter-buffer screen casting with normalized remote input back to the source,
  and zero-transcode HTTP-Range-style media casting for instant 4K seeking.

## Non-goals (for now)
- Cloud storage or accounts. Internet relay (a Send Anywhere-style 6-digit code
  over the WAN) is phase 4.
- Remote control *into* an iOS source. Apple provides no public system-wide
  input-injection API, so mirroring *from* iOS is view-only (whereas an iOS viewer
  can still control an Android or desktop source).

## Anti-goals
- Electron-class memory use, or any background daemon that drains battery.
- Silent trust: an unpaired device is never trusted without explicit confirmation.
- Sending a corrupted file that looks complete. Every file is BLAKE3-verified
  before atomic rename.

## Constraints
- The physical link sets a hard ceiling on speed. "Fastest" means saturating the
  link at the lowest CPU and memory cost.
- Mobile OSes restrict background networking, screen capture (Android
  `MediaProjection` consent; iOS `ReplayKit` Broadcast Upload Extension with a
  strict 50 MB memory ceiling) and input injection (Android `AccessibilityService`).
- iOS and macOS binaries can only be compiled and signed on macOS with Xcode.

## Approaches considered
| Approach | Trade-off | Verdict |
|---|---|---|
| **Rust core + QUIC (`quinn`) + thin native/Tauri shells** | Best performance per watt. One engine on all platforms. Shells use native hardware codecs (`MediaCodec`, `VideoToolbox`, `WebCodecs`). | **Chosen** |
| Flutter UI + Rust core (LocalSend-style) | Good UI reach, but adds a Dart runtime (~30–50 MB RSS) and complicates zero-copy hardware surface decoding. | Rejected (memory) |
| WebRTC everywhere | NAT traversal built in, but heavy stack, harder to tune for multi-Gbps bulk I/O, and default jitter buffers add latency. | Kept as a phase 4 option for WAN relay only |
| TCP + TLS custom protocol | Simple, but head-of-line blocking, no connection migration, and slower reconnects. | Rejected |

## Architecture
```
crates/
  surge-core     – shared async Rust engine:
    identity     – per-device self-signed Ed25519/ECDSA cert, device id = BLAKE3(cert DER)
    discovery    – mDNS (_surge._udp.local.) + UDP broadcast beacon on port 47801
    transport    – QUIC (quinn + rustls/ring), BBR, 16 MiB window, MTU 1452, 2 s keepalive
    trust        – 6-digit symmetric SAS pairing code + persistent trusted.tsv store
    session      – multiplexed control & data stream router per QUIC connection
    transfer     – Offer/Accept → 4 parallel uni-streams → positional pwrite/seek_write
                   → .surge-part + chunk bitmap sidecar → BLAKE3 verify → atomic rename
                   → send_with_retry reconnect & missing-chunk resume
    cast         – live screen frames (present-ASAP, drop-stale, IDR request on loss)
                   + RemoteMedia random-access Range serving + loopback HTTP Range bridge
    service      – high-level Surge embeddable engine + broadcast Event bus
  surge-cli      – `surge` binary: id, devices, send, listen, cast, mirror, bench, trust, api
  surge-ffi      – `libsurge_ffi` C ABI (`include/surge.h`) for Swift, Python, C#, Go, C/C++
  surge-android  – `libsurge_android` Rust JNI bridge with zero-copy direct ByteBuffer frames

bindings/
  python/        – zero-dependency `ctypes` Python client (`Surge` context manager)

apps/
  desktop/       – Tauri 2 app (Windows/macOS/Linux): drag-drop transfers, pairing modal,
                   WebCodecs low-latency mirror viewer with pointer/wheel/key/nav remote input
  android/       – Kotlin + Jetpack Compose + Share Sheet + foreground transfer service +
                   MediaProjection/MediaCodec H.264 hardware encoder + AccessibilityService input
  android-tv/    – 10-foot Leanback/Compose TV receiver: D-pad pairing, ExoPlayer media casts,
                   low-latency MediaCodec mirror viewer with TV remote D-pad control
  ios/           – SwiftUI + VideoToolbox hardware decoder + AVPlayer media casts +
                   ReplayKit Broadcast Upload Extension (<50 MB budget, VTCompressionSession)
```

## Surfaces: GUI, CLI, and Programmatic APIs
1. **Rust Embeddable API (`surge_core::service::Surge`):** Start an engine in a few
   lines of Rust, subscribe to typed `Event`s, and call `send`, `cast_media`,
   `cast_screen`, `respond`, and `peers`.
2. **CLI (`surge`):** Full feature parity for headless servers, SSH sessions, and
   shell scripts (`surge listen`, `surge send`, `surge cast`, `surge mirror`,
   `surge devices`, `surge trust`, `surge bench`). Note: `surge listen` pipes
   incoming screen mirrors to `mpv`/`ffplay`, which is view-only; interactive remote
   input is handled by the GUI apps and FFI viewers.
3. **Local HTTP + NDJSON Daemon (`surge api`):** Binds to `127.0.0.1:47880` by
   default with optional `SURGE_API_TOKEN` bearer auth. Exposes `GET /v1/info`,
   `GET /v1/peers`, `GET /v1/events` (streaming NDJSON), `POST /v1/send`,
   `POST /v1/respond`, and `POST /v1/cast` for any language or local automation.
4. **C ABI (`surge-ffi`) & Language Bindings:** Stable C header (`include/surge.h`)
   exporting lifecycle, discovery, async op-id transfers, media cast loopback URLs,
   raw Annex-B frame callbacks, and JSON `InputEvent` injection. Backed by
   `bindings/python/surge.py` (`ctypes`) and `crates/surge-android` (JNI).
5. **Native & Tauri GUI Apps:** Lightweight OS-native webview on desktop (Tauri 2,
   ~8.8 MB binary, no bundled Chromium) and native Kotlin/Swift shells on mobile/TV
   for direct access to `MediaCodec`, `MediaProjection`, `AccessibilityService`,
   `ExoPlayer`, `ReplayKit`, and `VideoToolbox`.

## Benchmark-Driven Tuning Findings
Measured on a 4-vCPU Linux VM (both sender and receiver running in one process over
loopback, full QUIC + TLS 1.3 + BLAKE3 verification + file I/O):

| Configuration | Size | Throughput | Total CPU (tx+rx) | Combined Peak RSS |
|---|---|---|---|---|
| Initial defaults (8 streams, 48 MiB window, disk) | 2.15 GB | 214 MB/s | 28.0 s | 198 MB |
| **Tuned defaults (4 streams, 16 MiB window, MTU 1452, tmpfs)** | **2.15 GB** | **364 MB/s (2.91 Gbit/s)** | **14.2 s** | **105.7 MB (~53 MB/side)** |
| Tuned defaults (4 streams, 16 MiB window, MTU 1452, tmpfs) | 1.07 GB | 353 MB/s (2.83 Gbit/s) | 7.1 s | 103.7 MB |
| Jumbo MTU ceiling (`--mtu 8952`, 4 streams, 16 MiB window) | 2.15 GB | 212 MB/s (1.70 Gbit/s) | 25.7 s | 97.8 MB |

Key takeaways:
- **16 MiB connection window + 4 streams** exceeds the bandwidth-delay product of
  LAN and Wi-Fi 6/7 while cutting peak memory in half and reducing cache misses.
- **Default `max_mtu = 1452`** avoids Wi-Fi router jumbo-probe blackholes and lets
  Linux UDP GSO (`UDP_SEGMENT`) pack ~44 QUIC packets per 64 KiB `sendmsg`, cutting
  kernel CPU time by ~45% compared to `8952` on non-jumbo links. Users on jumbo-frame
  10 GbE networks can pass `--mtu 8952`.
- **Future 10+ GbE scaling:** A single `quinn` endpoint/connection is roughly bound
  to one UDP socket / core (~3–4 Gbit/s in-process). Reaching 10+ Gbit/s will stripe
  chunks across 2–4 QUIC connections by sharing `DataRegistry` across connections.
