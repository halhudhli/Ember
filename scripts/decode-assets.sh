#!/usr/bin/env bash
# Binary assets (font, icon artwork) are stored base64-encoded in the
# repo in numbered .b64.NNN parts (each small enough for file-by-file
# GitHub writes) so the whole tree stays UTF-8 text; decode before building.
# Decoded outputs are gitignored. Idempotent.
#
# Each line: <parts prefix> <decoded output>. Parts that decode into
# Android res/ must live OUTSIDE res/ (aapt rejects any file in
# res/drawable that is not .png/.xml, so .b64.NNN parts there fail the build).
set -euo pipefail
cd "$(dirname "$0")/.."
while read -r parts out; do
  [[ -z "$parts" || "$parts" == \#* ]] && continue
  mkdir -p "$(dirname "$out")"
  cat "$parts".[0-9][0-9][0-9] | base64 -d > "$out.tmp"
  mv "$out.tmp" "$out"
  echo "decoded $out"
done <<'LIST'
bench/assets/IBMPlexSansArabic.ttf.b64 bench/assets/IBMPlexSansArabic.ttf
bench/assets/ember-icon-256.png.b64 bench/assets/ember-icon-256.png
bench/assets/ember-icon-256.rgba.b64 bench/assets/ember-icon-256.rgba
android/app/assets-b64/ic_launcher_foreground.png.b64 android/app/src/main/res/drawable/ic_launcher_foreground.png
LIST
