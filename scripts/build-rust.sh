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
cargo ndk \
  --target arm64-v8a \
  --platform 35 \
  --manifest-path bench/Cargo.toml \
  --output-dir android/app/src/main/jniLibs \
  build --release --lib

ls -lh android/app/src/main/jniLibs/arm64-v8a/
