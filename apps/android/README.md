# Surge for Android

Native Kotlin + Jetpack Compose Android app backed by the shared Rust engine via
`crates/surge-android` (`libsurge_android.so` JNI bridge).

## Features
- **Wi-Fi MulticastLock + Foreground Service (`SurgeService`)** so discovery and
  multi-gigabyte QUIC transfers stay alive when you switch apps or lock the phone.
- **System Share Sheet target** (`ACTION_SEND` / `ACTION_SEND_MULTIPLE`) and
  multi-file picker.
- **Whole-phone screen mirroring (`ScreenCaptureService`)**:
  `MediaProjection` → `VirtualDisplay` → hardware `MediaCodec` H.264 Surface
  encoder (`KEY_LOW_LATENCY = 1`, `KEY_PRIORITY = 0`, zero B-frames) → zero-copy
  direct `ByteBuffer` `Native.screenPush` over QUIC, with on-demand IDR sync frames
  (`PARAMETER_KEY_REQUEST_SYNC_FRAME`) and dynamic bitrate control.
- **Full remote control (`RemoteInputAccessibilityService`)**: multi-touch
  `dispatchGesture` with Android O+ stroke continuation (`continueStroke`), directional
  scroll swipes, `Back`/`Home`/`Recents`/`Lock` global actions, volume/media keys,
  and text/clipboard injection.
- **Cast receiver (`MediaPlayerActivity` & `MirrorViewerActivity`)**: Media3
  `ExoPlayer` over Surge's loopback HTTP Range bridge for original-quality video
  casts, plus low-latency hardware `MediaCodec` `SurfaceView` decoding for incoming
  screen mirrors.

## Build
1. Build and stage the Rust JNI library (`arm64-v8a`; set `SURGE_ANDROID_X86_64=1`
   to also build `x86_64` for emulators):
   ```bash
   ./apps/android/build-rust.sh
   ```
2. Build the APK with Gradle / Android Studio:
   ```bash
   cd apps/android
   gradle assembleDebug
   ```
