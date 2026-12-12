# CI

`.github/workflows/android.yml` is a fixed entry point: it checks out the code, restores caches and runs `ci/android.sh`. It should not need edits.

## Why

The Muse GitHub App (`meta-muse-ai`) has Contents read/write on this repo but no Workflows permission, so it cannot create or edit anything under `.github/workflows/` (GitHub returns `403 Resource not accessible by integration`). The workflow file is therefore static and tiny, and all mutable build logic lives in normal repo files.

## Where things live

- **Versions** (JDK, Android platform, build-tools, NDK, Rust targets, Gradle, apt packages, release rules): `ci/versions.conf`. It is `.conf`, not `.env`, because `*.env` is gitignored.
- **Steps** (apt packages, secret scan, SDK install, Rust tests, cargo-ndk, Gradle, APK naming, releases): `ci/android.sh`.
- **Release text**: `ci/release-notes.md`.
- **Secrets**: every repository secret is exported to `ci/android.sh` as an environment variable of the same name, so a new secret needs no workflow change.
- **Releases**: a pushed tag matching `RELEASE_TAG_PATTERN` (default `^phase-`) gets a GitHub release with the APK; each build of `main` replaces the `latest-build` pre-release with `ember-bench-latest.apk`.

## Rules

1. Never put version numbers or build steps in the workflow file.
2. Helper scripts are called through `bash`, so they need no executable bit in git.
3. Base64 asset parts that decode into `android/app/src/main/res/` must live outside `res/` (aapt rejects non-.png/.xml files there); list them in `scripts/decode-assets.sh`.
4. Run `bash -n ci/android.sh` and `python3 scripts/scan_secrets.py` before pushing.

## Note on the parallel version

`ci/android-build.sh` and `ci/static-workflow.yml.txt` were written in parallel with this setup. The workflow does not call them; `ci/android.sh` is the one with the fixes that produced the first green build (run 49029575579). Muse can decide whether to keep or remove them.
