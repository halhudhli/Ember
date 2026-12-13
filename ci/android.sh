#!/usr/bin/env bash
# Whole Android CI pipeline. Called by .github/workflows/android.yml (which stays fixed).
# Change versions in ci/versions.conf and steps here.
set -euo pipefail
# Surface the failing command as an annotation (run logs need sign-in).
trap 'echo "::error::ci/android.sh line $LINENO failed: $BASH_COMMAND"' ERR
cd "$(dirname "$0")/.."
# shellcheck disable=SC1091
source ci/versions.conf

log() { echo "::group::$*"; }
end() { echo "::endgroup::"; }

# ---- Secrets: export only EMBER_* repository secrets (values masked).
if [[ -n "${CI_SECRETS_JSON:-}" && "${CI_SECRETS_JSON}" != "null" ]]; then
  while IFS= read -r name; do
    [[ "$name" == EMBER_* ]] || continue
    value="$(jq -r --arg k "$name" '.[$k]' <<<"$CI_SECRETS_JSON")"
    echo "::add-mask::$value"
    export "$name=$value"
  done < <(jq -r 'keys[]' <<<"$CI_SECRETS_JSON")
fi
unset CI_SECRETS_JSON

# ---- Signing: persistent keystore from secrets when present.
# EMBER_KEYSTORE_B64 / EMBER_KEYSTORE_PASSWORD / EMBER_KEY_ALIAS /
# EMBER_KEY_PASSWORD. Absent = debug-signed test build (loud warning;
# updates then need uninstall first, wiping the encrypted session).
if [[ -n "${EMBER_KEYSTORE_B64:-}" ]]; then
  for required in EMBER_KEYSTORE_PASSWORD EMBER_KEY_ALIAS EMBER_KEY_PASSWORD; do
    if [[ -z "${!required:-}" ]]; then
      echo "::error::Missing required secret $required for release signing"
      exit 1
    fi
  done
  log "Release signing keystore"
  export EMBER_KEYSTORE_PATH="${RUNNER_TEMP:-/tmp}/ember-release.keystore"
  printf '%s' "$EMBER_KEYSTORE_B64" | base64 -d > "$EMBER_KEYSTORE_PATH"
  chmod 600 "$EMBER_KEYSTORE_PATH"
  unset EMBER_KEYSTORE_B64
  echo "persistent release signing enabled"
  end
else
  echo "::warning::EMBER_KEYSTORE_B64 secret absent: debug-signed test build; updating will require uninstall (session wiped). Add the four EMBER_KEYSTORE_* secrets for persistent signing."
fi

if [[ -n "${APT_PACKAGES:-}" ]]; then
  log "System packages"
  sudo apt-get update -qq && sudo apt-get install -y -qq $APT_PACKAGES >/dev/null
  end
fi

log "Secret and fixture scan"
python3 scripts/scan_secrets.py
end

log "JDK $JDK_VERSION"
jdk_var="JAVA_HOME_${JDK_VERSION}_X64"
export JAVA_HOME="${!jdk_var:?JDK $JDK_VERSION is not preinstalled on this runner}"
export PATH="$JAVA_HOME/bin:$PATH"
java -version
end

log "Android SDK packages"
export ANDROID_SDK_ROOT="${ANDROID_SDK_ROOT:-${ANDROID_HOME:?no Android SDK on runner}}"
SDKMANAGER="$ANDROID_SDK_ROOT/cmdline-tools/latest/bin/sdkmanager"
yes | "$SDKMANAGER" --licenses >/dev/null || true
"$SDKMANAGER" --install "$ANDROID_PLATFORM" "$ANDROID_BUILD_TOOLS" "ndk;$ANDROID_NDK_VERSION"
export ANDROID_NDK_HOME="$ANDROID_SDK_ROOT/ndk/$ANDROID_NDK_VERSION"
export ANDROID_NDK_ROOT="$ANDROID_NDK_HOME"
end

log "Rust"
for t in $RUST_TARGETS; do rustup target add "$t"; done
rustc --version
end

log "Gradle $GRADLE_VERSION"
GRADLE_HOME="$HOME/ci-tools/gradle-$GRADLE_VERSION"
if [[ ! -x "$GRADLE_HOME/bin/gradle" ]]; then
  mkdir -p "$HOME/ci-tools"
  curl -fsSL -o /tmp/gradle.zip "https://services.gradle.org/distributions/gradle-$GRADLE_VERSION-bin.zip"
  unzip -q -o /tmp/gradle.zip -d "$HOME/ci-tools"
fi
export PATH="$GRADLE_HOME/bin:$PATH"
gradle --version
end

log "Decode assets"
bash scripts/decode-assets.sh
end

log "Rust unit tests (host)"
(cd bench && cargo test --lib)
end

log "Rust cdylib (cargo-ndk)"
bash scripts/build-rust.sh
end

log "Assemble APK"
(cd android && gradle :app:assembleRelease --stacktrace --no-daemon)
end

log "APK inspection"
AAPT2="$ANDROID_SDK_ROOT/build-tools/${ANDROID_BUILD_TOOLS#build-tools;}/aapt2"
"$AAPT2" dump badging android/app/build/outputs/apk/release/app-release.apk || true
"$AAPT2" dump badging android/app/build/outputs/apk/release/app-release.apk \
  | grep "package: name='${APP_APPLICATION_ID}'" >/dev/null
"$AAPT2" dump badging android/app/build/outputs/apk/release/app-release.apk \
  | grep "versionName='${APP_VERSION_NAME}'" >/dev/null
"$AAPT2" dump badging android/app/build/outputs/apk/release/app-release.apk \
  | grep "versionCode='${APP_VERSION_CODE}'" >/dev/null
unzip -l android/app/build/outputs/apk/release/app-release.apk \
  | grep 'lib/arm64-v8a/libember_bench.so' >/dev/null
unzip -l android/app/build/outputs/apk/release/app-release.apk | grep -E 'lib/|\.dex' || true
# Native-load forensics: what the Rust cdylib needs at dlopen time.
READELF="$ANDROID_NDK_HOME/toolchains/llvm/prebuilt/linux-x86_64/bin/llvm-readelf"
"$READELF" -d android/app/src/main/jniLibs/arm64-v8a/libember_bench.so | grep -E 'NEEDED|FLAGS|INIT' || true
# Regression guard (v4 tablet UnsatisfiedLinkError). No grep -q:
# with pipefail, grep -q exiting early SIGPIPEs the producer and
# fails the check even when the pattern matched (exit 74). the GameActivity
# C++ glue references std::__ndk1 symbols, so libc++_shared must be
# both declared in DT_NEEDED and packaged in the APK. Fail the build
# here instead of on the owner's tablet.
"$READELF" -d android/app/src/main/jniLibs/arm64-v8a/libember_bench.so \
  | grep 'Shared library: \[libc++_shared.so\]' >/dev/null
unzip -l android/app/build/outputs/apk/release/app-release.apk \
  | grep 'lib/arm64-v8a/libc++_shared.so' >/dev/null
# The packaged libc++ must export the symbol the glue references
# (NDK r28's copy does not; the libmpv AAR's older copy does).
mkdir -p /tmp/apk-lib-check
unzip -o -q android/app/build/outputs/apk/release/app-release.apk \
  'lib/arm64-v8a/libc++_shared.so' -d /tmp/apk-lib-check
NM="$ANDROID_NDK_HOME/toolchains/llvm/prebuilt/linux-x86_64/bin/llvm-nm"
"$NM" -D /tmp/apk-lib-check/lib/arm64-v8a/libc++_shared.so \
  | grep '_ZNSt6__ndk113__hash_memoryEPKvm' >/dev/null
end

ref="${GITHUB_REF_NAME:-local}"
mkdir -p dist
apk="dist/ember-${ref//\//-}.apk"
cp android/app/build/outputs/apk/release/app-release.apk "$apk"
ls -lh dist/

# ---- Releases (only on pushes, never on pull requests).
[[ "${GITHUB_EVENT_NAME:-}" == "push" || "${GITHUB_EVENT_NAME:-}" == "workflow_dispatch" ]] || exit 0
notes="ci/release-notes.md"

if [[ "${GITHUB_REF_TYPE:-}" == "tag" && "$ref" =~ $RELEASE_TAG_PATTERN ]]; then
  log "Release $ref"
  if gh release view "$ref" >/dev/null 2>&1; then
    gh release upload "$ref" "$apk" --clobber
  else
    gh release create "$ref" "$apk" --title "$ref" --notes-file "$notes"
  fi
  end
elif [[ "$ref" == "main" && -n "${ROLLING_TAG:-}" ]]; then
  log "Rolling pre-release $ROLLING_TAG"
  latest="dist/${ROLLING_APK_NAME:-ember-latest.apk}"
  legacy="dist/${ROLLING_APK_LEGACY_NAME:-ember-bench-latest.apk}"
  cp "$apk" "$latest"
  cp "$apk" "$legacy"
  # Update assets in place: deleting first would 404 the owner's
  # stable link during the window (and forever if create failed).
  if gh release view "$ROLLING_TAG" >/dev/null 2>&1; then
    gh release upload "$ROLLING_TAG" "$latest" "$legacy" --clobber
    gh release edit "$ROLLING_TAG" --prerelease \
      --title "Latest build of main (${GITHUB_SHA:0:7})" --notes-file "$notes"
  else
    gh release create "$ROLLING_TAG" "$latest" "$legacy" --prerelease --target "$GITHUB_SHA" \
      --title "Latest build of main (${GITHUB_SHA:0:7})" --notes-file "$notes"
  fi
  end
fi
