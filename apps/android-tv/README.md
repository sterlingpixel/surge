# Surge for Android TV

10-foot Leanback receiver app (`LEANBACK_LAUNCHER`) for Android TV / Google TV,
powered by `crates/surge-android` (`libsurge_android.so`).

## Features
- **Always-ready TV receiver** advertising on Wi-Fi / Ethernet via mDNS + UDP
  beacon with automatic screen wake-lock while active.
- **D-pad pairing modal** showing the large 6-digit SAS verification code on the
  TV with auto-focused `Accept & Pair` / `Decline` controls.
- **Zero-transcode 4K media cast player**: Media3 `ExoPlayer` streaming directly
  from Surge's local HTTP Range bridge (`127.0.0.1:<port>/media`), with D-pad
  Left/Right +/- 10 s instant Range seeking and Center/Play-Pause toggle.
- **Buffer-less screen mirror receiver**: Hardware `MediaCodec` (`KEY_LOW_LATENCY`,
  `KEY_PRIORITY = 0`) `SurfaceView` decoder that forwards TV remote D-pad, Home,
  and Play/Pause keys back to controllable phone/desktop sources.

## Build
```bash
./apps/android/build-rust.sh
cd apps/android-tv
gradle assembleDebug
```
