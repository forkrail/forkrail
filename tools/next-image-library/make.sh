#!/usr/bin/env bash
# make.sh <folder> [next versions]: the test app on each Next version, in six variants:
#   plain    a middleware that leaves /_next/image out; nothing uses Next's image library
#   route    /api/thumb imports sharp
#   mwall    the middleware runs on every path, /_next/image too
#   rewrite  /pic is rewritten to /_next/image
#   og       /opengraph-image and /api/og are drawn by next/og, whose traces name sharp from Next 16
#   ogsharp  /api/og asks next/og for its sharp renderer
# Each ends up in <folder>/<version>/<variant>, installed and ready for `forkrail build`.
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
into="$1"
shift
mkdir -p "$into"
one() {
  local v="$1" react=18.3.1 d="$into/$1"
  case "$v" in 15.* | 16.*) react=19.2.0 ;; esac
  rm -rf "$d" && mkdir -p "$d" && cp -R "$here/app" "$d/plain"
  mkdir -p "$d/plain/public"
  python3 "$here/photo.py" "$d/plain/public/photo.png"
  cp "$d/plain/public/photo.png" "$d/plain/app/hero.png"
  echo "{\"name\":\"image-library\",\"private\":true,\"scripts\":{\"build\":\"next build\"},\"dependencies\":{\"next\":\"$v\",\"react\":\"$react\",\"react-dom\":\"$react\",\"sharp\":\"0.33.5\"}}" > "$d/plain/package.json"
  (cd "$d/plain" && npm install --no-audit --no-fund --no-progress)
  for x in route mwall rewrite og; do cp -R "$d/plain" "$d/$x"; done
  mkdir -p "$d/route/app/api/thumb" && cp "$here/thumb.js" "$d/route/app/api/thumb/route.js"
  mkdir -p "$d/og/app/api/og" && cp "$here/og.js" "$d/og/app/api/og/route.js" && cp "$here/opengraph-image.js" "$d/og/app/"
  cp -R "$d/og" "$d/ogsharp" && sed -i.bak "s/height: 300 }/height: 300, renderer: 'sharp' }/" "$d/ogsharp/app/api/og/route.js" && rm "$d/ogsharp/app/api/og/route.js.bak"
  python3 - "$d" <<'PY'
import pathlib, sys
d = pathlib.Path(sys.argv[1])
mw = d / 'mwall/middleware.js'
mw.write_text(''.join(line for line in mw.read_text().splitlines(True) if not line.startswith('export const config')))
config = d / 'rewrite/next.config.js'
config.write_text(config.read_text() + "module.exports.rewrites = async () => [{ source: '/pic', destination: '/_next/image' }, { source: '/shot', destination: '/photo.png' }]\n")
PY
}
jobs=()
for v in ${*:-13.5.11 14.2.35 15.5.31 16.2.12 16.5.3}; do
  one "$v" > "$into/$v.log" 2>&1 &
  jobs+=("$!:$v")
done
failed=0
for job in "${jobs[@]}"; do
  if wait "${job%%:*}"; then echo "${job#*:} ready"; else echo "${job#*:} failed:" >&2; tail -20 "$into/${job#*:}.log" >&2; failed=1; fi
done
exit "$failed"
