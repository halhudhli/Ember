EMBER Phase 0a bench APK (arm64-v8a, minSdk 35, targetSdk 37).

Test against PHASE-0A-ACCEPTANCE.md on the MagicPad 3:
pick a 1080p H.264 file, verify HUD current-vo=mediacodec_embed
and hwdec-current=mediacodec, transparent panel over video,
Arabic SRT rendering, then the 4K HEVC HDR10 sample and the
30-minute watchdog run. Export the watchdog log from the app
and attach HUD screenshots + log to the acceptance report.
