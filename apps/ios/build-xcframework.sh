#!/usr/bin/env bash
# Builds SurgeFFI.xcframework for iOS (device + simulator) and macOS.
# Must be run on macOS with Xcode command-line tools and Rust targets installed.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
OUT="$(cd "$(dirname "$0")" && pwd)/SurgeFFI.xcframework"
STAGE="$(mktemp -d)"
trap 'rm -rf "$STAGE"' EXIT

TARGETS=(
  aarch64-apple-ios
  aarch64-apple-ios-sim
  aarch64-apple-darwin
)

for t in "${TARGETS[@]}"; do
  rustup target add "$t" >/dev/null 2>&1 || true
  cargo build --manifest-path "$ROOT/Cargo.toml" --release -p surge-ffi --target "$t"
done

mkdir -p "$STAGE/headers"
cp "$ROOT/crates/surge-ffi/include/surge.h" "$STAGE/headers/surge.h"
cat > "$STAGE/headers/module.modulemap" <<'EOF'
module SurgeFFI {
    header "surge.h"
    export *
}
EOF

rm -rf "$OUT"
xcodebuild -create-xcframework \
  -library "$ROOT/target/aarch64-apple-ios/release/libsurge_ffi.a" -headers "$STAGE/headers" \
  -library "$ROOT/target/aarch64-apple-ios-sim/release/libsurge_ffi.a" -headers "$STAGE/headers" \
  -library "$ROOT/target/aarch64-apple-darwin/release/libsurge_ffi.a" -headers "$STAGE/headers" \
  -output "$OUT"

echo "Built $OUT"
