# Surge — Design

## Intent
One app, on every major OS (Windows, macOS, Linux, Android, iOS, Android TV, and
others where feasible), that combines the best of AirDrop, Send Anywhere, Xender,
Quick Share, LocalSend and scrcpy:

1. **File transfer**: any device to any device, as fast as the link allows.
2. **Casting**: mirror the whole phone screen, or cast a single media file, to any
   other device. Sharp fullscreen output, no buffering, and full remote control
   where the OS permits it.

It has to beat the competition on speed, CPU and memory use. Connecting should be
seamless and drops should go unnoticed.

## Goals
- Zero-config discovery on the LAN. One-time pairing, then trusted devices
  connect without asking again.
- Throughput close to the line rate on Wi-Fi 6/7 and 10 GbE, with low CPU use.
- Transfers survive Wi-Fi blips, IP changes and app restarts (resume, no restart).
- End-to-end encryption on every connection, with no accounts and no cloud
  needed for LAN use.
- One shared Rust engine (`surge-core`), with a thin native shell per platform.
- Low-latency screen and media casting with input sent back to the source.

## Non-goals (for now)
- Cloud storage or accounts. Internet relay (a Send Anywhere-style 6-digit code
  over the internet) is phase 4.
- Remote control of iOS. Apple provides no input-injection API, so iOS casting
  is view-only.

## Anti-goals
- Electron-class memory use, or any background daemon that drains battery.
- Silent trust: a device must never be trusted without an explicit pairing.
- Sending a corrupted file that looks complete. Every file is hash-verified.

## Constraints
- The physical link sets a hard ceiling on speed. "Fastest" means using the most
  of it at the lowest CPU cost.
- Mobile OSes restrict background networking, screen capture (Android
  MediaProjection consent, iOS ReplayKit with a 50 MB extension memory cap) and
  input injection (Android AccessibilityService or ADB).
- iOS and macOS binaries can only be built on macOS with Xcode.

## Approaches considered
| Approach | Trade-off | Verdict |
|---|---|---|
| **Rust core + QUIC (quinn) + thin native/Tauri shells** | Best performance per watt. One engine on all platforms. Shells need per-platform code for capture. | **Chosen** |
| Flutter UI + Rust core (LocalSend-style) | Good UI reach, but adds a Dart runtime (~30–50 MB RSS) and a second language. | Rejected (memory) |
| WebRTC everywhere | NAT traversal for free, but a heavy stack, harder to tune for bulk throughput, and its jitter buffers add latency. | Kept as a phase 4 option for internet relay only |
| TCP + TLS custom protocol | Simple, but head-of-line blocking, no connection migration, and slow reconnects. | Rejected |

## Architecture
```
surge-core (Rust lib)
  identity    – per-device self-signed cert, device id = BLAKE3(cert)
  discovery   – mDNS (_surge._udp) + UDP broadcast beacon fallback
  transport   – QUIC endpoint, BBR, tuned windows, 1 s keepalive, pinned certs
  pairing     – 6-digit code derived from both cert fingerprints, shown on both screens
  trust       – trusted-device store (TOFU after pairing)
  transfer    – manifest → parallel chunk streams → positional writes → BLAKE3 verify
                → resume bitmap sidecar → auto-reconnect + resume
  cast        – session protocol: video access units on a uni stream, input events
                back on a bi stream, media-cast = ranged file streaming
surge-cli     – send / receive / devices / bench / cast (desktop, headless, scripting)
apps/         – per-platform shells (Tauri 2 desktop+mobile, Android native capture,
                Android TV receiver, iOS ReplayKit extension)
```

### Transfer protocol
- Control bi-stream: `Hello` → `Offer{files}` → `Accept{resume map}` → `Done/Verify`.
- Data: N parallel uni-streams (default 8). Each carries `ChunkHeader{file, offset, len}`
  followed by the bytes. Chunks are 4 MiB by default.
- The receiver preallocates `*.surge-part` and writes chunks at their offsets,
  with a sidecar bitmap of completed chunks.
- When every chunk is in, it verifies BLAKE3 and atomically renames the file.
- Connection lost → sender reconnects with backoff (by address or rediscovery)
  and resends only missing chunks.

### Casting protocol
- `CastStart{kind: Screen|Media, codec, w, h, fps}` on the control stream.
- Screen: encoded access units (H.264/H.265/AV1 from hardware encoders) on a uni
  stream with `FrameHeader{pts, keyframe, len}`. The receiver renders with no
  jitter buffer (present ASAP, drop stale frames). It asks for a keyframe on
  loss and runs adaptive bitrate from RTT and loss stats.
- Input: `InputEvent{Touch|Key|Scroll|Text}` back to the source over a bi stream.
- Media cast: the receiver pulls byte ranges of the file over QUIC streams
  (like HTTP range requests) and plays it with the native player. There is no
  transcoding, so the original quality is kept and seeking is instant.

## What this phase delivers vs. later
- **Phase 1 (this build):** surge-core (identity, discovery, transport, pairing,
  trust, transfer with resume and reconnect), CLI, tests, loopback benchmark.
- **Phase 2:** cast protocol in core, media cast end-to-end in CLI, desktop screen
  capture/encode/decode.
- **Phase 3:** platform shells (Tauri 2 desktop/mobile UI, Android
  MediaProjection + MediaCodec + AccessibilityService, Android TV receiver, iOS
  ReplayKit).
- **Phase 4:** internet relay / NAT traversal, Wi-Fi Direct / AWDL-style direct links.

## Left to the builder
Chunk size, stream count and window sizes are tuned by benchmark. The UI look is
decided in phase 3.
