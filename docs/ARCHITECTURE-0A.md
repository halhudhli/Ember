# Phase 0a architecture

## The gate

Slint on Android normally runs on `NativeActivity`, whose rendering
surface is the *window* surface. A video `SurfaceView` punches a hole
in that window, which would also punch out any UI Slint paints there.
That path cannot composite UI over video.

## Chosen path: GameActivity + two SurfaceViews

- `BenchActivity : GameActivity`. GameActivity renders into its own
  `SurfaceView` inside the normal view hierarchy, so sibling views
  composite normally.
- Rust depends on `i-slint-backend-android-activity` directly with
  features `aa-06` + `game-activity` (Slint's
  `backend-android-activity-06` feature forces `native-activity`, so it
  is deliberately not used; the platform is set manually).
- Kotlin inserts a dedicated video `SurfaceView` *below* the Slint
  surface and configures the Slint surface with
  `PixelFormat.TRANSLUCENT`, `setZOrderOnTop(true)` and
  `setZOrderMediaOverlay(true)`. The activity window is translucent
  and Slint's `Window` background is `transparent`; panels paint
  translucent charcoal. SurfaceFlinger alpha-composites the Slint
  plane over the video plane.
- libmpv (`io.github.midasvo:libmpv` AAR, GPL-3.0-or-later) drives the
  video surface with `vo=mediacodec_embed` + `hwdec=mediacodec`,
  `sub-visibility=no`, `osd-level=0`. The decoder writes straight to
  the compositor layer; no frame enters this process. No `vo=gpu`,
  no `mediacodec-copy`, no `SurfaceTexture`/`TextureView`, no WebView.
- Surface loss (background/rotation): save position, stop the VO
  (`vo=null`), detach; on regain, re-attach, restore
  `vo=mediacodec_embed`, reopen the file and seek to the saved
  position. `hwdec`/`vo` are never changed on a playing file outside
  this stop/reopen cycle.

## Bridge

- Rust UI callbacks call Kotlin `Bridge` statics via JNI through the
  activity class loader (SAF pickers, player commands, share sheet).
- Kotlin pushes player state + HUD text to Rust at 4 Hz
  (`Bridge.nativePlayerState`); subtitle file text is parsed in Rust
  (`bench/src/srt.rs`, unit-tested, Arabic/BiDi/diacritics fixture).
- SAF video is passed to mpv as `fd://<fd>` (no file copy).
- Watchdog thread (Rust) logs sync_file/dmabuf/total fd/RSS/CPU every
  10 s to `watchdog.csv` + `watchdog.json` in the files dir, exported
  via the Android share sheet. Crash reader: `ApplicationExitInfo`
  last-exit summary in the HUD + Rust panic hook file.

## Known risks CI/device must prove

1. Skia/OpenGL EGL config alpha on this device + translucent holder
   format actually yields alpha compositing (acceptance criterion 2).
2. `mediacodec_embed` in the AAR build reports literal
   `current-vo=mediacodec_embed`, `hwdec-current=mediacodec`
   (criterion 1) for both H.264 1080p and HEVC 10-bit HDR10.
3. GameActivity surface discovery in the view hierarchy and touch
   routing to Slint above the video view.
4. `fd://` playback + seeking from SAF descriptors.
5. GameActivity AAR is pinned to 4.4.0 to match the headers vendored
   in android-activity 0.6.1 (a mismatch aborts in RegisterNatives),
   and AppCompat is declared explicitly because GameActivity extends
   AppCompatActivity while its POM declares no dependencies.
