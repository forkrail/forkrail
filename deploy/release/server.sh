#!/usr/bin/env bash
# Make the files servers install forkrail from, for Intel and ARM, for publish.sh to sign and put
# in a release; and the packs their builds fetch (deploy/server/tools.py).
#
#   deploy/release/server.sh WEB_DIR OUT_DIR [x86_64|aarch64]
#
# WEB_DIR is the dashboard's checkout, taken at its HEAD. OUT_DIR gets, for each processor (or the
# one named), forkrail-server-linux-<arch>.tar.gz with its .sha256 (deploy/server/pack.sh) and
# its packs in tools/; and server.json, which says what they were made from. For a release, OUT_DIR
# is bundle.sh's folder with `.server` after it: `publish.sh DIR` takes them from there.
#
# FORKRAIL_SERVER_WORK (default target/server) keeps the images what apps run on is taken from, about
# 10 GB for both, so the next run downloads only what changed. The same images make the same files:
# a server fetches or unpacks nothing again that didn't change.
#
# Needs cargo-zigbuild, the Rust targets <arch>-unknown-linux-gnu, npm, git, unzip and python3 (3.11
# or newer). Not root, nor GNU's programs: a Mac will do.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
SERVER="$ROOT/deploy/server"
log() { echo "==> $*" >&2; }
die() { echo "$*" >&2; exit 1; }

[ $# = 2 ] || [ $# = 3 ] || { sed -n '2,18s/^# \{0,1\}//p' "$0" >&2; exit 2; }
web="$(cd "$1" && pwd)"
mkdir -p "$2"
OUT="$(cd "$2" && pwd)"
archs="${3:-x86_64 aarch64}"
for arch in $archs; do case "$arch" in x86_64 | aarch64) ;; *) die "not a processor: $arch" ;; esac; done
for tool in cargo-zigbuild npm git unzip python3; do command -v "$tool" >/dev/null || die "needs $tool"; done
python3 -c 'import sys; sys.exit(sys.version_info < (3, 11))' || die "needs Python 3.11 or newer"
command -v zstd >/dev/null || python3 -c 'import compression.zstd' 2>/dev/null || die "needs zstd"
[ -e "$web/.git" ] || die "no dashboard checkout at $web"
# As bundle.sh: no paths of this machine's in the binaries, no macOS attributes in the archives.
export RUSTFLAGS="${RUSTFLAGS:+$RUSTFLAGS }--remap-path-prefix=$HOME=~"
export COPYFILE_DISABLE=1

WORK="${FORKRAIL_SERVER_WORK:-$ROOT/target/server}"
mkdir -p "$WORK"
WORK="$(cd "$WORK" && pwd)"
if [ "$(uname -s)" = Darwin ] && ! mount | grep -qF " on $WORK ("; then
  # Linux has files whose names differ in `A` and `a` alone, which a Mac's disk takes for one.
  [ -f "$WORK.sparseimage" ] || hdiutil create -quiet -type SPARSE -fs 'Case-sensitive APFS' -size 60g -volname forkrail-server "$WORK.sparseimage"
  hdiutil attach -quiet -nobrowse -mountpoint "$WORK" "$WORK.sparseimage"
  trap 'hdiutil detach -quiet "$WORK" || true' EXIT
fi
touch "$WORK/.case"
[ ! -e "$WORK/.CASE" ] || die "$WORK is on a disk that takes A and a for one file: set FORKRAIL_SERVER_WORK to a folder on another"

rm -f "$OUT/server.json"
# This computer's own CLI, which builds the dashboard.
(cd "$ROOT" && cargo build --release -p forkrail-cli >&2)
for arch in $archs; do
  target="$arch-unknown-linux-gnu"
  log "building the programs for $arch"
  (cd "$ROOT" && cargo zigbuild --release --target "$target.2.34" --bins -p forkrail-cli -p forkrail-helper -p forkrail-router -p forkrail-runtime -p forkrail-builder -p forkrail-server >&2)
  log "making what apps and builds run on, for $arch"
  case "$arch" in x86_64) lambda=x86_64 ;; aarch64) lambda=arm64 ;; esac
  python3 "$SERVER/base.py" "$WORK/base-$arch" "$lambda" >&2
  python3 "$SERVER/tools.py" "$WORK/tools-$arch" "$OUT/tools" "$arch" >&2
  log "building the dashboard for $arch ($web at $(git -C "$web" rev-parse --short HEAD))"
  bash "$SERVER/web.sh" "$arch" "$ROOT/target/$target/release" "$web" "$WORK/web-$arch.tgz"
  bash "$SERVER/pack.sh" "$arch" "$ROOT/target/$target/release" "$WORK/base-$arch/base.tgz" "$OUT/tools/tools-$arch.json" "$WORK/web-$arch.tgz" "$OUT"
done

# What publish.sh checks: the version, the commits, and whose releases the CLI in them trusts (a
# test key from FORKRAIL_RELEASE_KEY, or forkrail's own).
key="${FORKRAIL_RELEASE_KEY:-$(grep -v '^#' "$ROOT/deploy/release/release-key.pub" | grep -m1 .)}"
version="$(sed -n 's/^version = "\(.*\)"/\1/p' "$ROOT/crates/cli/Cargo.toml" | head -1)"
cat > "$OUT/server.json" <<JSON
{
  "version": "$version",
  "commit": "$(git -C "$ROOT" rev-parse HEAD)",
  "web_commit": "$(git -C "$web" rev-parse HEAD)",
  "release_key": "$(printf '%s' "$key" | tr -d '[:space:]')"
}
JSON
log "the files for servers, in $OUT:"
ls -l "$OUT" "$OUT/tools" >&2
