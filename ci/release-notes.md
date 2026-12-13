EMBER Phase 1 (0.2.4-phase1, app.ember.player, arm64-v8a, minSdk 35).

Scroll/display smoothness (mawj-equivalent in Rust/Slint): persistent
models with per-card poster updates (no rebuild, no scroll reset),
18-item home rows, manual card/row windowing, cheap focused-only
shadow + 1.07/220ms focus scale, 250ms poster crossfade, 230ms
focus-backdrop debounce with a single load path, scroll-aware
decode/cycling pause (resume 220ms after stop), LRU poster cache
protecting visible cards, continue-watching backdrop cards, and
scroll frame p50/p95 in Settings diagnostics + exported log.

Single APK: EMBER login (email/password or device-link) over the
owner's account, profile picker + server-verified PIN, read-only
sync (addons as configured, library, continue watching), cinematic
home catalog rows (ar-SA) with focus backdrop + title page, library
grid, settings (account/profile, optional in-app TMDB key stored
Keystore-encrypted, cache, diagnostics), Phase 0a bench + crash
reader inside the same APK from Settings.

Account server settings are embedded defaults; the owner only enters
email/password (or device-link). All text entry uses a native
Android EditText sheet (Slint TextInput receives no IME letters
through GameActivity on the owner's tablet). Test against
PHASE-1-ACCEPTANCE.md on the MagicPad 3. If this build is
debug-signed (no keystore secrets yet), updating requires uninstall
first, which wipes the encrypted session — see
PHASE-1-ACCEPTANCE.md for the one-time persistent-signing setup.
