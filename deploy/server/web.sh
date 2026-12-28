#!/usr/bin/env bash
# Build the dashboard for servers of one processor, for pack.sh: `forkrail-web-built`, in a .tar.gz.
#
#   deploy/server/web.sh x86_64|aarch64 BIN_DIR WEB_DIR OUT_TGZ [FORKRAIL]
#
# BIN_DIR holds the programs built for it (its forkrail-runtime goes into the build), and WEB_DIR is
# the dashboard's checkout, taken at its HEAD. FORKRAIL is this checkout's `forkrail` for the
# computer this runs on: target/release/forkrail unless it's given.
#
# It's one build for every server, which each publishes with an id of its own (`forkrail
# own-dashboard`): its settings come when it runs, so nothing of a server is in it. Beside it are the
# licences of what it and forkrail's programs are built with, THIRD-PARTY-NOTICES.txt.
set -euo pipefail
[ $# = 4 ] || [ $# = 5 ] || { sed -n '2,11s/^# \{0,1\}//p' "$0" >&2; exit 2; }
arch="$1" bin="$2" web="$3" out="$4"
root="$(cd "$(dirname "$0")/../.." && pwd)"
forkrail="${5:-$root/target/release/forkrail}"
case "$arch" in x86_64 | aarch64) ;; *) echo "not a processor: $arch" >&2; exit 2 ;; esac
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
mkdir "$work/src" "$work/out"
git -C "$web" archive --format=tar --prefix=forkrail-web/ HEAD | tar -xf - -C "$work/src"
cat > "$work/request.json" <<JSON
{"id": "00000000", "project": "forkrail-web", "target": "production", "base_domain": "forkrail.invalid", "deployer": "forkrail release"}
JSON
FORKRAIL_SERVER=1 FORKRAIL_SERVER_PROCESSOR="$arch" FORKRAIL_NO_SOURCE=1 FORKRAIL_BOOTSTRAP="$bin/forkrail-runtime" \
  "$forkrail" build "$work/src/forkrail-web" --out "$work/out/forkrail-web-built" --request "$work/request.json" >&2
[ ! -e "$work/out/forkrail-web-built/source.zip" ] || { echo "the dashboard's build kept its source" >&2; exit 1; }
python3 -I "$root/deploy/release/notices.py" "$root" "$work/out/THIRD-PARTY-NOTICES.txt" "$work/src/forkrail-web" >&2
tar --no-xattrs -C "$work/out" -czf "$out" forkrail-web-built THIRD-PARTY-NOTICES.txt
ls -l "$out" >&2
