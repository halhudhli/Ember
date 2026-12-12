# CI

`.github/workflows/android.yml` is a fixed entry point: it checks out the code, restores caches and runs `ci/android.sh`. It should not need edits.

- **Versions** (JDK, Android platform, build-tools, NDK, Rust targets, Gradle, release rules): `ci/versions.conf`.
- **Steps** (secret scan, SDK install, tests, cargo-ndk, Gradle, APK naming, releases): `ci/android.sh`.
- **Release text**: `ci/release-notes.md`.
- **Secrets**: every repository secret is exported to `ci/android.sh` as an environment variable of the same name, so a new secret needs no workflow change.
- **Releases**: a pushed tag matching `RELEASE_TAG_PATTERN` (default `^phase-`) gets a GitHub release with the APK; each build of `main` replaces the `latest-build` pre-release with `ember-bench-latest.apk`.
