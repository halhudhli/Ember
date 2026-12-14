# EMBER

Personal, Arabic RTL-first entertainment app in Rust + Slint.
Identity: a rising incense-smoke ribbon from a glowing ember; the
transparent UI panels are smoke over the artwork. Personal use,
open source (GPL-3.0-or-later), ships no media.

Full plan: [PLAN.md](PLAN.md) ·
Phase 1 acceptance: [PHASE-1-ACCEPTANCE.md](PHASE-1-ACCEPTANCE.md) ·
Phase 0a acceptance: [PHASE-0A-ACCEPTANCE.md](PHASE-0A-ACCEPTANCE.md) ·
Architecture notes: [docs/ARCHITECTURE-0A.md](docs/ARCHITECTURE-0A.md)

## Status: Phase 4 live TV + upcoming (0.5.4-phase4)

Single APK `app.ember.player` (arm64-v8a, minSdk 35, targetSdk 37):
EMBER login (email/password or device-link) over the owner's Nuvio
account, profiles + server-verified PIN, **read-only** sync (addons
exactly as configured, library, continue watching), cinematic
catalog home (ar-SA, focus backdrop, first-tap focus / second-tap
title page), library grid, settings with optional in-app TMDB key
(Keystore-encrypted), and the Phase 0a bench + crash reader inside
the same APK. Rust core (`ureq`+rustls, serde) + Slint UI; Kotlin is
a thin shell (activities, Keystore vault, libmpv surface).
Live TV (0.5.4): channel guide panel (past/now/next), catch-up archive playback (M3U schemes, Xtream timeshift, Stalker) with archive badge/filter, start-over, return-to-live and per-playlist time correction, Xtream/Stalker movies + series sections (posters, episodes, lazy bounded fetch), manual live recording via mpv stream-record, save-to-device for archive programmes, mature EPG (manual channel mapping, region filter, per-playlist offset, every advertised guide source tried), per-playlist User-Agent/DNS/auto-refresh, bounded load stages with Arabic outcomes, freeze/reconnect policy, EPG disk cache, account line, channel sort, recents and zap. Multiview is not included: the player has a single video surface by design.
No server values, keys, or configured addon URLs are in this repo:
the account server is configured once in-app and stored encrypted
on-device. Owner test steps: PHASE-1-ACCEPTANCE.md.

### Owner test steps (MagicPad 3)

1. Install the APK from the `phase-0a-v1` GitHub release.
2. Open EMBER Bench; the black splash fades to the transparent UI.
3. Tap **فتح فيديو** and pick a 1080p H.264 file.
   - HUD must show `current-vo: mediacodec_embed` and
     `hwdec-current: mediacodec` literally.
   - Video must be visible through the translucent panels; controls
     must respond to touch above the video.
4. Tap **ترجمة SRT** and pick an Arabic SRT (mixed Arabic/English/
   digits + diacritics): correct shaping and BiDi, no clipping.
5. Play/pause, drag the seek bar, double-tap left/right thirds (±10 s).
6. Rotate the tablet and background/foreground the app: playback
   resumes within ±2 s, panel and subtitle intact.
7. Repeat with the 4K HEVC 10-bit HDR10 sample; check the HUD HDR line.
8. Play continuously for 30 minutes. Watchdog samples every 10 s
   (sync_file within ±50 after the first minute, RSS growth < 25 MB,
   frame p95 ≤ 8.3 ms while interacting).
9. Tap **تصدير السجل** and share `watchdog.csv`/`watchdog.json`;
   attach HUD screenshots for both samples to the acceptance report.

Any failure on the video path (step 3) or transparency stops the
project at this gate with an evidence report, per the plan.

## Build

CI (`.github/workflows/android.yml`) builds everything: secret/fixture
scan, Rust host tests, cargo-ndk arm64 cdylib, Gradle release APK
(debug-signed, bench only), artifact upload, and a GitHub release on
`phase-0a-v*` tags.

Local build needs JDK 17, Android SDK platform 37 + NDK, Rust stable
with `aarch64-linux-android`, and cargo-ndk:

Binary assets (font, icon) are stored base64-encoded (`.b64`) so the
repo tree stays UTF-8 text; `scripts/decode-assets.sh` (called by
`build-rust.sh` and CI) materializes them before building.

```sh
./scripts/build-rust.sh
cd android && gradle :app:assembleRelease
```

## Layout

- `bench/` — Rust core + Slint UI (player shell, bench, sync/catalog/TMDB, image pipeline, SRT, watchdog, JNI bridge); directory name kept from Phase 0a
- `android/` — Gradle project: GameActivity shell, video SurfaceView,
  libmpv player controller, SAF pickers, crash reader, share sheet
- `scripts/` — Rust build, asset decoding, secret/fixture scanner
- `docs/` — architecture notes
