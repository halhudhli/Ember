<<<<<<< HEAD
# CI

`.github/workflows/android.yml` is a fixed entry point: it checks out the code, restores caches and runs `ci/android.sh`. It should not need edits.

- **Versions** (JDK, Android platform, build-tools, NDK, Rust targets, Gradle, release rules): `ci/versions.conf`.
- **Steps** (secret scan, SDK install, tests, cargo-ndk, Gradle, APK naming, releases): `ci/android.sh`.
- **Release text**: `ci/release-notes.md`.
- **Secrets**: every repository secret is exported to `ci/android.sh` as an environment variable of the same name, so a new secret needs no workflow change.
- **Releases**: a pushed tag matching `RELEASE_TAG_PATTERN` (default `^phase-`) gets a GitHub release with the APK; each build of `main` replaces the `latest-build` pre-release with `ember-bench-latest.apk`.
=======
# CI split: static workflow + repo script

## Why

The Muse GitHub App (`meta-muse-ai`) has Contents read/write on this
repo but **no Workflows permission**, and its owner does not request
one, so Muse cannot create or edit anything under
`.github/workflows/` (GitHub returns
`403 Resource not accessible by integration`). The repo owner must not
have to edit GitHub files by hand.

Root fix (proposed by Claude): make the workflow file **static and
tiny**, pushed once by someone whose GitHub App has Workflows
permission (Claude), and put **all mutable build logic** in normal
repo files Muse can edit.

## The split

- `.github/workflows/android.yml` — static, never edited in normal
  development. It only: checks out the repo, sets up JDK 17
  (Temurin) and the Android SDK base, runs `bash ci/android-build.sh`
  (via bash, so the script needs no executable bit in git),
  uploads `dist/*.apk` as the `ember-bench-apk` artifact, and
  publishes a GitHub release with `dist/*.apk` on `phase-0a-v*` tags.
  Triggers: push to `main`, `phase-0a-v*` tags, manual
  `workflow_dispatch`. Permissions: `contents: write`.
- `ci/android-build.sh` — everything that changes: secret/fixture
  scan, SDK package versions (`platforms;android-37.0`,
  `build-tools;37.0.0`, `ndk;28.2.13676358`), Rust toolchain/target,
  asset decoding, Rust host tests, cargo-ndk build, Gradle version,
  `assembleRelease`, and staging the APK as
  `dist/ember-bench-${GITHUB_REF_NAME}.apk`.
- `ci/static-workflow.yml.txt` — the exact content the static
  workflow file must have, kept in the repo as reference. If the
  workflow ever needs a change, someone with Workflows permission
  copies this file to `.github/workflows/android.yml`.

## Rules

1. Never put version numbers or build steps in the workflow file.
2. Bump SDK/NDK/Gradle/Rust versions only in `ci/android-build.sh`.
3. Keep the artifact contract stable: APK(s) in `dist/*.apk`.
4. Run `bash -n ci/android-build.sh` and
   `python3 scripts/scan_secrets.py` before pushing changes.
>>>>>>> origin/main
