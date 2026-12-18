#!/usr/bin/env bash
# Turns the website screenshots from the app e2e run into the site's images.
#
#   scripts/site-screenshots.sh <shots-dir>
#
# <shots-dir> holds site-<scene>-light.png and site-<scene>-dark.png, as written by
# `crates/flint-e2e/tests/app/site_shots.rs` into FLINT_AUTOMATION_SCREENSHOTS. For each it writes
# into site/img/: <scene>-<theme>-1280.webp, <scene>-<theme>-<width>.webp at the native width
# when wider, and <scene>-<theme>-1280.png; and og.png (1200x630) from the dark Home shot.
# Metadata is stripped, files are mode 0644. Needs cwebp (brew install webp) and sips.
set -euo pipefail

[ $# -eq 1 ] && [ -d "$1" ] || { sed -n '2,10p' "$0"; exit 2; }
shots=$1
for tool in cwebp sips; do
  command -v "$tool" >/dev/null || { echo "missing $tool (cwebp: brew install webp)" >&2; exit 1; }
done
out="$(cd "$(dirname "$0")/.." && pwd)/site/img"
mkdir -p "$out"
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

width_of() { sips -g pixelWidth "$1" | awk '/pixelWidth/ { print $2 }'; }
height_of() { sips -g pixelHeight "$1" | awk '/pixelHeight/ { print $2 }'; }

# A PNG $2 wide (sips copies no EXIF from the rendered PNG, which has none).
png_at() { sips -s format png --resampleWidth "$2" "$1" --out "$3" >/dev/null; }
webp_at() { cwebp -quiet -q 82 -m 6 -metadata none -resize "$2" 0 "$1" -o "$3"; }

written=()
found=0
for png in "$shots"/site-*-light.png "$shots"/site-*-dark.png; do
  [ -f "$png" ] || continue
  found=1
  base=$(basename "$png" .png)
  name=${base#site-}
  width=$(width_of "$png")
  webp_at "$png" 1280 "$out/$name-1280.webp"
  written+=("$name-1280.webp")
  if [ "$width" -gt 1280 ]; then
    webp_at "$png" "$width" "$out/$name-$width.webp"
    written+=("$name-$width.webp")
  fi
  png_at "$png" 1280 "$out/$name-1280.png"
  written+=("$name-1280.png")
done
[ "$found" = 1 ] || { echo "no site-*-light.png or site-*-dark.png in $shots" >&2; exit 1; }

# The social card: the dark Home shot cut to 1.905:1 from the top, then 1200x630.
home="$shots/site-home-dark.png"
if [ -f "$home" ]; then
  w=$(width_of "$home")
  h=$(height_of "$home")
  crop=$((w * 630 / 1200))
  [ "$crop" -le "$h" ] || crop=$h
  sips -s format png --cropToHeightWidth "$crop" "$w" --cropOffset 0 0 "$home" --out "$tmp/og.png" >/dev/null
  sips -z 630 1200 "$tmp/og.png" --out "$out/og.png" >/dev/null
  written+=("og.png")
fi

printf '%-34s %11s %9s\n' file pixels KiB
for file in "${written[@]}"; do
  chmod 0644 "$out/$file"
  if [[ $file == *.png ]]; then
    xattr -c "$out/$file" 2>/dev/null || true
  fi
  pixels="$(width_of "$out/$file" 2>/dev/null || echo ?)x$(height_of "$out/$file" 2>/dev/null || echo ?)"
  printf '%-34s %11s %9s\n' "$file" "$pixels" "$(( $(stat -f%z "$out/$file") / 1024 ))"
done
