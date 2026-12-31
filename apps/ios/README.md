# Surge for iOS & iPadOS

Native SwiftUI application plus ReplayKit Broadcast Upload Extension linked
against `crates/surge-ffi` (`SurgeFFI.xcframework`).

## Platform Constraints
- **macOS + Xcode required to build:** Apple toolchains and code-signing are only
  available on macOS.
- **Outbound iOS screen mirroring is view-only:** Apple provides no public API for
  system-wide synthetic touch/key injection on iOS, so `SampleHandler.swift`
  advertises `controllable: false`. When an iPhone or iPad is *viewing* an Android
  or desktop mirror (`ScreenViewerSheet`), full touch and navigation remote control
  works normally.
- **50 MB ReplayKit extension cap:** `BroadcastExtension/SampleHandler.swift`
  disables mDNS/beacon threads inside the extension, connects directly to the
  target `ip:port` shared via App Group `group.dev.surge.app`, and encodes
  `CVPixelBuffer` frames with hardware `VTCompressionSession` (real-time, zero
  B-frames).

## Build (on macOS)
1. Build the multi-arch XCFramework (`aarch64-apple-ios`, `aarch64-apple-ios-sim`,
   `aarch64-apple-darwin`):
   ```bash
   ./apps/ios/build-xcframework.sh
   ```
2. Generate the Xcode project with [XcodeGen](https://github.com/yonaskolb/XcodeGen)
   and open it in Xcode:
   ```bash
   cd apps/ios
   xcodegen generate
   open Surge.xcodeproj
   ```
3. Configure your Apple Developer Team & App Group (`group.dev.surge.app`) on both
   the `Surge` and `SurgeBroadcast` targets, then build and run.
