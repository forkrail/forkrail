#!/usr/bin/env bash
# Pack the image optimizer (deploy/image) for servers of one processor, as `image.zip`: sharp's
# build for it, and serve.mjs, which the runtime starts as an app.
#
#   deploy/server/image.sh x86_64|aarch64 OUT_DIR
set -euo pipefail
[ $# = 2 ] || { sed -n '2,5s/^# \{0,1\}//p' "$0" >&2; exit 2; }
case "$1" in x86_64) cpu=x64 ;; aarch64) cpu=arm64 ;; *) echo "not a processor: $1" >&2; exit 2 ;; esac
here="$(cd "$(dirname "$0")" && pwd)"
mkdir -p "$2"
out="$(cd "$2" && pwd)"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
cp "$here"/../image/{index,serve,sanitize-exif}.mjs "$here"/../image/package{,-lock}.json "$work/"
cd "$work"
npm ci --omit=dev --os=linux --cpu="$cpu" --libc=glibc --ignore-scripts --no-audit --no-fund --silent >&2
[ -d "node_modules/@img/sharp-linux-$cpu" ] || { echo "sharp's build for $1 didn't install" >&2; exit 1; }
# Its WebAssembly build is for where there's no native one.
rm -rf node_modules/@img/sharp-wasm32 node_modules/@emnapi node_modules/.package-lock.json
find . -exec touch -t 198001010000 {} +
rm -f "$out/image.zip"
find . -type f | LC_ALL=C sort | zip -X -q "$out/image.zip" -@
ls -l "$out/image.zip" >&2
