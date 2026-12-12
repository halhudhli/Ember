#!/usr/bin/env bash
# Build the Rust bench cdylib for arm64-v8a and stage it for Gradle.
set -euo pipefail
cd "$(dirname "$0")/.."
bash scripts/decode-assets.sh

rustup target add aarch64-linux-android
if ! command -v cargo-ndk >/dev/null 2>&1; then
  cargo install cargo-ndk --locked
fi

# ANDROID_NDK_HOME / ANDROID_NDK_ROOT must point at the NDK (CI sets it).
# Slint's Android backend build script locates android.jar via
# ANDROID_HOME/platforms/android-<api>; API 37 ships as android-37.0,
# so point it at the jar explicitly.
if [ -n "${ANDROID_HOME:-}" ]; then
  export ANDROID_PLATFORM="${ANDROID_PLATFORM:-37}"
  if [ -z "${ANDROID_JAR:-}" ]; then
    for jar in "$ANDROID_HOME/platforms/android-37/android.jar" \
               "$ANDROID_HOME/platforms/android-37.0/android.jar"; do
      if [ -f "$jar" ]; then export ANDROID_JAR="$jar"; break; fi
    done
  fi
fi
# cargo-ndk resolves the manifest from the working directory.
(cd bench && cargo ndk \
  --target arm64-v8a \
  --platform 35 \
  --output-dir ../android/app/src/main/jniLibs \
  build --release --lib)

ls -lh android/app/src/main/jniLibs/arm64-v8a/
