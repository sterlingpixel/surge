#!/usr/bin/env bash
# Cross-compiles crates/surge-android (`libsurge_android.so`) for Android ABIs
# (arm64-v8a and optionally x86_64) and copies them into apps/android and
# apps/android-tv jniLibs/.
#
# Requires ANDROID_NDK_HOME (or ANDROID_HOME/ndk/<version>).
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"

if [[ -z "${ANDROID_NDK_HOME:-}" ]]; then
  for base in "${ANDROID_HOME:-}" "${ANDROID_SDK_ROOT:-}" "$HOME/Android/Sdk" "$HOME/.android/sdk"; do
    if [[ -n "$base" && -d "$base/ndk" ]]; then
      ANDROID_NDK_HOME="$(ls -1d "$base/ndk/"* 2>/dev/null | sort -V | tail -1 || true)"
      [[ -n "$ANDROID_NDK_HOME" ]] && break
    fi
  done
fi

if [[ -z "${ANDROID_NDK_HOME:-}" || ! -d "$ANDROID_NDK_HOME" ]]; then
  echo "error: ANDROID_NDK_HOME not found. Install NDK (e.g. 'android sdk install \"ndk;27.2.12479018\"')." >&2
  exit 1
fi

HOST_TAG="$(uname -s | tr '[:upper:]' '[:lower:]')-$(uname -m)"
TOOLCHAIN="$ANDROID_NDK_HOME/toolchains/llvm/prebuilt/$HOST_TAG/bin"
if [[ ! -d "$TOOLCHAIN" ]]; then
  TOOLCHAIN="$(ls -1d "$ANDROID_NDK_HOME/toolchains/llvm/prebuilt/"*/bin | head -1)"
fi

API="${ANDROID_API:-26}"

build_abi() {
  local target="$1" clang_prefix="$2" abi="$3"
  local env_target
  env_target="$(echo "$target" | tr '[:lower:]-' '[:upper:]_')"

  rustup target add "$target" >/dev/null 2>&1 || true

  export "CC_${target//-/_}=$TOOLCHAIN/${clang_prefix}${API}-clang"
  export "AR_${target//-/_}=$TOOLCHAIN/llvm-ar"
  export "CARGO_TARGET_${env_target}_LINKER=$TOOLCHAIN/${clang_prefix}${API}-clang"

  echo "==> Building surge-android for $target ($abi, API $API)"
  cargo build --manifest-path "$ROOT/Cargo.toml" --release -p surge-android --target "$target"

  for app in android android-tv; do
    local dst="$ROOT/apps/$app/app/src/main/jniLibs/$abi"
    mkdir -p "$dst"
    cp "$ROOT/target/$target/release/libsurge_android.so" "$dst/libsurge_android.so"
    echo "    staged -> apps/$app/app/src/main/jniLibs/$abi/libsurge_android.so"
  done
}

build_abi "aarch64-linux-android" "aarch64-linux-android" "arm64-v8a"
if [[ "${SURGE_ANDROID_X86_64:-0}" == "1" ]]; then
  build_abi "x86_64-linux-android" "x86_64-linux-android" "x86_64"
fi
