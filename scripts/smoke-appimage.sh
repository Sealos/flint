#!/usr/bin/env bash
# Checks a packaged AppImage without a display or a cluster:
#
#   scripts/smoke-appimage.sh <AppImage> <version>
#
# `--version` must print "flint <version>" (arguments pass through the AppImage), and LICENSE and
# LICENSE-LUCIDE must be inside. Runs with APPIMAGE_EXTRACT_AND_RUN=1, since CI runners have no
# FUSE.
set -euo pipefail

if [ $# -ne 2 ]; then
  echo "usage: $0 <AppImage> <version>" >&2
  exit 2
fi
appimage=$(cd "$(dirname "$1")" && pwd)/$(basename "$1")
version=${2#v}
export APPIMAGE_EXTRACT_AND_RUN=1

scratch=$(mktemp -d)
trap 'rm -rf "$scratch"' EXIT
# Each extract-and-run launch extracts to $TMPDIR/appimage_extracted_<md5> and deletes it on exit,
# so concurrent launches sharing a TMPDIR could delete each other's files. Keep ours private.
mkdir -p "$scratch/tmp"
export TMPDIR=$scratch/tmp
# The log file's location: never the real one when run locally.
mkdir -p "$scratch/home"
export HOME=$scratch/home XDG_STATE_HOME=$scratch/state

got=$("$appimage" --version)
if [ "$got" != "flint $version" ]; then
  echo "error: --version printed \"$got\", want \"flint $version\"" >&2
  exit 1
fi
echo "--version: $got"

# The notices travel with the AppImage: Flint's LICENSE, and LICENSE-LUCIDE for the Lucide icons
# compiled into the binary.
repo=$(cd "$(dirname "$0")/.." && pwd)
(cd "$scratch" && "$appimage" --appimage-extract 'usr/share/doc/flint/*' >/dev/null)
for notice in LICENSE crates/flint-app/assets/icons/LICENSE-LUCIDE; do
  name=$(basename "$notice")
  if ! cmp -s "$scratch/squashfs-root/usr/share/doc/flint/$name" "$repo/$notice"; then
    echo "error: the AppImage has no usr/share/doc/flint/$name" >&2
    exit 1
  fi
done
echo "notices: LICENSE, LICENSE-LUCIDE"
# Release builds set THIRD_PARTY_NOTICES to the file that must be inside.
if [ -n "${THIRD_PARTY_NOTICES:-}" ]; then
  if [ ! -s "$THIRD_PARTY_NOTICES" ] ||
    ! cmp -s "$scratch/squashfs-root/usr/share/doc/flint/THIRD-PARTY-NOTICES.txt" "$THIRD_PARTY_NOTICES"; then
    echo "error: the AppImage has no matching usr/share/doc/flint/THIRD-PARTY-NOTICES.txt" >&2
    exit 1
  fi
  if [ ! -s "${RUST_LIBRARY_NOTICES:-}" ] ||
    ! cmp -s "$scratch/squashfs-root/usr/share/doc/flint/COPYRIGHT-library.html" "$RUST_LIBRARY_NOTICES"; then
    echo "error: the AppImage has no matching usr/share/doc/flint/COPYRIGHT-library.html" >&2
    exit 1
  fi
  echo "notices: THIRD-PARTY-NOTICES.txt, COPYRIGHT-library.html"
fi
