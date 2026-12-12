#!/usr/bin/env bash
# EMBER Android CI build — ALL mutable build logic lives here.
#
# Why: the Muse GitHub App has Contents write but no Workflows
# permission, so .github/workflows/android.yml is a tiny static file
# (pushed once by someone with Workflows permission) that only checks
# out the repo, sets up JDK 17 + Android SDK base, runs this script,
# and uploads dist/*.apk. Every version bump or build change happens
# in this file, which Muse can edit freely. See ci/README.md.
set -euo pipefail
cd "$(dirname "$0")/.."

# ---- Versions (edit here, never in the workflow file) ----
SDK_PLATFORM="platforms;android-37.0"
BUILD_TOOLS="build-tools;37.0.0"
NDK_PACKAGE="ndk;28.2.13676358"
NDK_VERSION="28.2.13676358"
GRADLE_VERSION="9.6.0"
RUST_TARGET="aarch64-linux-android"

echo "== Secret and fixture scan =="
python3 scripts/scan_secrets.py

echo "== Toolchain checks =="
java -version
: "${ANDROID_SDK_ROOT:=${ANDROID_HOME:-}}"
if [ -z "$ANDROID_SDK_ROOT" ]; then
  echo "ANDROID_SDK_ROOT/ANDROID_HOME not set (static workflow must run setup-android)" >&2
  exit 1
fi
export ANDROID_SDK_ROOT ANDROID_HOME="$ANDROID_SDK_ROOT"

echo "== Install SDK platform, build-tools, NDK =="
yes | sdkmanager --licenses >/dev/null || true
sdkmanager --install "$SDK_PLATFORM" "$BUILD_TOOLS" "$NDK_PACKAGE"
export ANDROID_NDK_HOME="$ANDROID_SDK_ROOT/ndk/$NDK_VERSION"
export ANDROID_NDK_ROOT="$ANDROID_NDK_HOME"

echo "== Rust toolchain =="
if ! command -v rustup >/dev/null 2>&1; then
  curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --default-toolchain stable
  export PATH="$HOME/.cargo/bin:$PATH"
fi
rustup toolchain install stable
rustup default stable
rustup target add "$RUST_TARGET"
rustc --version
cargo --version

echo "== Decode binary assets (font/icon stored base64) =="
./scripts/decode-assets.sh

echo "== Rust unit tests (host) =="
(cd bench && cargo test --lib)

echo "== Build Rust cdylib (cargo-ndk) =="
./scripts/build-rust.sh

echo "== Gradle =="
if command -v gradle >/dev/null 2>&1; then
  GRADLE_BIN="$(command -v gradle)"
else
  GRADLE_HOME="/tmp/gradle-$GRADLE_VERSION"
  if [ ! -x "$GRADLE_HOME/bin/gradle" ]; then
    curl -fsSL -o /tmp/gradle.zip \
      "https://services.gradle.org/distributions/gradle-$GRADLE_VERSION-bin.zip"
    unzip -q -o /tmp/gradle.zip -d /tmp
  fi
  GRADLE_BIN="$GRADLE_HOME/bin/gradle"
fi
"$GRADLE_BIN" --version

echo "== Assemble bench APK =="
(cd android && "$GRADLE_BIN" :app:assembleRelease --stacktrace)

echo "== Stage APK in dist/ =="
mkdir -p dist
cp android/app/build/outputs/apk/release/app-release.apk \
   "dist/ember-bench-${GITHUB_REF_NAME:-local}.apk"
ls -lh dist/
