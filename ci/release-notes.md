EMBER Phase 1 (0.2.1-phase1, app.ember.player, arm64-v8a, minSdk 35).

Single APK: EMBER login (email/password or device-link) over the
owner's account, profile picker + server-verified PIN, read-only
sync (addons as configured, library, continue watching), cinematic
home catalog rows (ar-SA) with focus backdrop + title page, library
grid, settings (account/profile, optional in-app TMDB key stored
Keystore-encrypted, cache, diagnostics), Phase 0a bench + crash
reader inside the same APK from Settings.

First run asks once for the account server URL + public key (stored
encrypted on-device only; nothing embedded in repo/APK). Test
against PHASE-1-ACCEPTANCE.md on the MagicPad 3. Installs beside the
old app.ember.bench. If this build is debug-signed (no keystore
secrets yet), updating requires uninstall first, which wipes the
encrypted session — see PHASE-1-ACCEPTANCE.md for the one-time
persistent-signing setup.
