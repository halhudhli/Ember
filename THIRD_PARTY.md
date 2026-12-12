# Third-party components

| Component | Use | Licence |
|---|---|---|
| Slint 1.19.1 (incl. i-slint-backend-android-activity, Skia renderer) | UI toolkit + Android backend | GPL-3.0-only OR Slint Royalty-free OR Slint Software licence; this project uses it under GPL-3.0 |
| libmpv / mpv + FFmpeg + libplacebo via `io.github.midasvo:libmpv:1.4.0` AAR (Kotlin wrapper `dev.jdtech.mpv`; transitively brings kotlinx-coroutines-core, Apache-2.0) | Video playback engine | GPL-3.0-or-later |
| AndroidX GameActivity `androidx.games:games-activity:4.4.0` | Activity + rendering SurfaceView | Apache-2.0 |
| AndroidX AppCompat `androidx.appcompat:appcompat:1.8.0` | Required superclass of GameActivity (its POM declares no dependencies); also provides FileProvider + activity-result APIs | Apache-2.0 |
| IBM Plex Sans Arabic (bundled font) | Arabic UI/subtitle font | SIL Open Font License 1.1 (see `bench/assets/IBMPlexSansArabic-OFL.txt`) |
| jni crate 0.21 | Rust↔Kotlin bridge | MIT OR Apache-2.0 |
| EMBER icon concept artwork | App icon / splash | Generated for this project; project-owned |

No media content is bundled or shipped. Test videos and subtitles are
supplied by the owner on-device via the system file picker.

## Why each dependency (minimalism rule)

Owner requirement: fastest/lightest stack for smoothness. Every dependency
must earn its place; anything not needed for the current phase is excluded.

- **Rust** — native code, no GC pauses, no runtime; the UI logic compiles
  to a single small cdylib. Chosen over Kotlin/Compose for the UI layer
  precisely for frame-time predictability at 120–165 Hz.
- **Slint** — declarative UI compiled to native Rust, GPU-rendered (Skia),
  no WebView, no JS bridge, no view hierarchy overhead. Features are
  trimmed (`default-features = false`, only `std` + `compat-1-2`): no
  image decoders (splash icon is raw RGBA), no software renderer, no
  accessibility stack in the bench.
- **i-slint-backend-android-activity (game-activity feature)** — the only
  Slint Android backend variant whose rendering surface lives in the
  Android view hierarchy, which is what allows a video SurfaceView under
  a translucent Slint surface. Direct dependency instead of Slint's
  `backend-android-activity-06` feature because that feature forces
  NativeActivity (window-surface hole-punch, unusable here — see
  `docs/ARCHITECTURE-0A.md`).
- **jni crate** — thin, zero-cost JNI bindings for the Rust↔Kotlin bridge;
  no code generation, no runtime.
- **AndroidX GameActivity 4.4.0** — provides the activity + SurfaceView
  hosting the Slint backend expects. Pinned to 4.4.0 to match the
  GameActivity headers vendored in android-activity 0.6.1; a version
  mismatch aborts at runtime in RegisterNatives.
- **AndroidX AppCompat** — unavoidable: GameActivity extends
  AppCompatActivity and its POM declares no dependencies, so without this
  the app crashes at startup with NoClassDefFoundError. We use none of
  its UI widgets; it also supplies FileProvider (watchdog log sharing)
  and the activity-result contracts (SAF pickers).
- **libmpv AAR** — the playback engine. `vo=mediacodec_embed` +
  `hwdec=mediacodec` means decoded frames never enter our process: zero
  frame copies, minimal CPU/battery. Bundling mpv/FFmpeg/libplacebo
  native libs is the one deliberate size cost; it replaces writing a
  player from scratch.
- **IBM Plex Sans Arabic** — one 236 KB font file, imported at compile
  time, so Arabic shaping/BiDi/diacritics render identically regardless
  of device fonts. No font-loading code at runtime.

Deliberately excluded in Phase 0a: image decoders, HTTP clients, JSON
libraries (watchdog JSON is written by hand), logging frameworks,
analytics, and any WebView.
