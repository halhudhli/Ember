#!/usr/bin/env bash
# Binary assets (font, icon artwork) are stored base64-encoded in the
# repo in numbered .b64.NNN parts (each small enough for file-by-file
# GitHub writes) so the whole tree stays UTF-8 text; decode before building.
# Decoded outputs are gitignored. Idempotent.
set -euo pipefail
cd "$(dirname "$0")/.."
for b64 in \
  bench/assets/IBMPlexSansArabic.ttf.b64 \
  bench/assets/ember-icon-256.png.b64 \
  bench/assets/ember-icon-256.rgba.b64 \
  android/app/src/main/res/drawable/ic_launcher_foreground.png.b64
do
  out="${b64%.b64}"
  cat "$b64".[0-9][0-9][0-9] | base64 -d > "$out.tmp"
  mv "$out.tmp" "$out"
  echo "decoded $out"
done
