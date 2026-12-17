#!/usr/bin/env bash
# Renders every icon from assets/qsorder-icon.svg (the whole logo) and, below 128 px where the
# lettering cannot be read, assets/qsorder-icon-small.svg (the logo without it).
# Needs resvg (cargo install resvg), ImageMagick and the Tauri CLI (cargo install tauri-cli).
set -euo pipefail
cd "$(dirname "$0")/.."
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

full() { resvg -w "$1" -h "$1" assets/qsorder-icon.svg "$2"; }
small() { resvg -w "$1" -h "$1" assets/qsorder-icon-small.svg "$2"; }
pick() { if [ "$1" -lt 128 ]; then small "$@"; else full "$@"; fi; }
ico() {
  local out=$1 files=()
  shift
  for n in "$@"; do pick "$n" "$tmp/ico-$n.png"; files+=("$tmp/ico-$n.png"); done
  magick "${files[@]}" "$out"
}

# Desktop app: Tauri makes every size (and the macOS .icns) from the whole logo; then each PNG and
# the .ico are rendered again at their own size.
full 1024 "$tmp/icon-1024.png"
(cd src-tauri && cargo tauri icon "$tmp/icon-1024.png" > /dev/null 2>&1 && rm -rf icons/android icons/ios)
for f in src-tauri/icons/*.png; do pick "$(magick identify -format %w "$f")" "$f"; done
ico src-tauri/icons/icon.ico 16 24 32 48 64 256

# Console program (.exe icon and the web GUI's favicon) and the GUI's top bar.
ico qsorder.ico 16 24 32 48 64 128 256
full 192 qsorder-mark.png

# Microsoft Store package: every scale Windows asks for. Square44x44 is the taskbar and Start
# menu icon, so always the small version. StoreLogo is one large file with no scale variants:
# the installer then scales it to fill its box (with variants it draws the logo at 50 px). It has
# square corners, so none of the installer's grey box shows round them.
a=src-tauri/msix/Assets
rm -rf "$a" && mkdir -p "$a"
for s in 100 200 400; do
  small $((44 * s / 100)) "$a/Square44x44Logo.scale-$s.png"
  full $((150 * s / 100)) "$a/Square150x150Logo.scale-$s.png"
done
sed 's/ rx="184"//' assets/qsorder-icon-small.svg > "$tmp/square.svg"
resvg -w 256 -h 256 "$tmp/square.svg" "$a/StoreLogo.png"
for n in 16 24 32 48 256; do
  small "$n" "$a/Square44x44Logo.targetsize-$n.png"
  cp "$a/Square44x44Logo.targetsize-$n.png" "$a/Square44x44Logo.targetsize-${n}_altform-unplated.png"
done
echo "icons rendered"
